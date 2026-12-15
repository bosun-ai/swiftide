#![cfg(feature = "tree-sitter-oracle-forms")]

use swiftide_integrations::treesitter::oracle_forms::{Module, ReferenceKind as Kind, links};

fn targets<'a>(module: &'a Module, owner: &str, kind: Kind) -> Vec<&'a str> {
    module
        .references
        .iter()
        .filter(|r| r.owner == owner && r.kind == kind)
        .map(|r| r.target.as_str())
        .collect()
}

#[test]
fn inline_views_restore_the_outer_source_list_after_nested_expressions() {
    let m = Module::parse(r#"<FormModule Name="Shop">
        <RecordGroup Name="Results" RecordGroupQuery="SELECT * FROM (SELECT * FROM products WHERE x IN (1,2)) p, customers c"/>
        </FormModule>"#).unwrap();
    assert_eq!(
        targets(&m, "Results", Kind::Table),
        ["products", "customers"]
    );
}

#[test]
fn quoted_names_and_source_lists_keep_each_original_location() {
    let xml = r#"<FormModule Name="Shop">
        <Block Name="Lines" QueryDataSourceName="EMP e, hr.&quot;Stock, Items&quot; i" DMLDataName="EMP"/>
        <RecordGroup Name="Report" RecordGroupQuery="SELECT &quot;O&quot;.&quot;Unit Cost&quot;, id, 'skip' FROM &quot;Order&quot; &quot;O&quot;"/>
        </FormModule>"#;
    let m = Module::parse(xml).unwrap();
    assert_eq!(
        targets(&m, "Lines", Kind::Table),
        ["EMP", r#"hr."Stock, Items""#, "EMP"]
    );
    assert_eq!(targets(&m, "Report", Kind::Table), [r#""Order""#]);
    assert_eq!(
        targets(&m, "Report", Kind::Column),
        [r#""Order"."Unit Cost""#, r#""Order".id"#]
    );
    let locations: Vec<_> = m
        .references
        .iter()
        .filter(|r| r.kind == Kind::Table)
        .map(|r| &xml[r.span.clone()])
        .collect();
    assert_eq!(
        locations,
        [
            "EMP",
            "hr.&quot;Stock, Items&quot;",
            "EMP",
            "&quot;Order&quot;"
        ]
    );
}

#[test]
fn aliases_hide_the_original_table_name() {
    let m = Module::parse(r#"<FormModule Name="Shop">
        <RecordGroup Name="Report" RecordGroupQuery="SELECT emp.id FROM emp e JOIN dept emp ON emp.id = e.id"/>
        </FormModule>"#).unwrap();
    assert_eq!(
        targets(&m, "Report", Kind::Column),
        ["dept.id", "dept.id", "emp.id"]
    );
}

#[test]
fn aggregate_arguments_are_columns_but_declared_variables_and_parameters_are_not() {
    let m = Module::parse("procedure loads(p_id in number, p_status varchar2) is v_flag varchar2(2); begin
       select max(sal), min(bonus) into :a, :b from emp where v_flag = 'Y' and p_id = id and p_status = 'X'; end;").unwrap();
    assert_eq!(
        targets(&m, "loads", Kind::Column),
        ["emp.sal", "emp.bonus", "emp.id"]
    );
}

#[test]
fn nested_functions_return_control_to_the_outer_routine_and_packages_end() {
    let m = Module::parse("package body dates is
          procedure show_day is
            function label return number is begin if ready then read_day(); end if; return 1; end label;
          begin render(label()); end show_day;
        end dates;
        procedure helper is begin finish(); end;").unwrap();
    let def = |name| m.definitions.iter().find(|d| d.name == name).unwrap();
    assert_eq!(def("helper").parent, None);
    assert_eq!(
        def("dates.show_day.label").parent,
        Some(def("dates.show_day").span.start)
    );
    assert_eq!(
        targets(&m, "dates.show_day.label", Kind::Call),
        ["read_day"]
    );
    assert_eq!(
        targets(&m, "dates.show_day", Kind::Call),
        ["render", "label"]
    );
    assert_eq!(targets(&m, "helper", Kind::Call), ["finish"]);
}

#[test]
fn a_local_declaration_shadows_only_calls_in_its_scope() {
    let m = Module::parse(r#"<FormModule Name="Shop">
        <AttachedLibrary Name="Util" LibraryLocation="util.pll"/>
        <Trigger Name="Local" TriggerText="DECLARE PROCEDURE ping IS BEGIN NULL; END; BEGIN ping; END;"/>
        <Trigger Name="Shared" TriggerText="BEGIN ping; own_proc; END;"/>
        <ProgramUnit Name="own_proc" ProgramUnitText="procedure own_proc is begin null; end;"/>
        </FormModule>"#).unwrap();
    let util =
        Module::parse("procedure ping is begin null; end; procedure own_proc is begin null; end;")
            .unwrap();
    let linked = links([("shop.xml", &m), ("util.pld", &util)]);
    assert_eq!(targets(&m, "Shop.Local", Kind::Call), ["ping"]);
    let local = m
        .references
        .iter()
        .find(|r| r.owner == "Shop.Local")
        .unwrap();
    let nested = m
        .definitions
        .iter()
        .find(|d| d.name == "Shop.Local.ping")
        .unwrap();
    assert_eq!(local.local_definition, Some(nested.span.start));
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].reference.owner, "Shop.Shared");
    assert_eq!(linked[0].definition.name, "ping");
}

#[test]
fn library_paths_are_resolved_before_matching_routines() {
    let form = |path| {
        Module::parse(&format!(
            r#"<FormModule Name="Shop">
        <AttachedLibrary Name="Common" LibraryLocation="{path}"/>
        <Trigger Name="Check" TriggerText="ping; pong;"/></FormModule>"#
        ))
        .unwrap()
    };
    let a = Module::parse("procedure pong is begin null; end;").unwrap();
    let b = Module::parse("procedure ping is begin null; end;").unwrap();
    let selected = form(r"A\common.pll");
    let linked = links([
        ("shop.xml", &selected),
        ("a/common.pld", &a),
        ("b/common.pld", &b),
    ]);
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].target_file, "a/common.pld");
    let unknown = form("common.pll");
    assert!(
        links([
            ("shop.xml", &unknown),
            ("a/common.pld", &a),
            ("b/common.pld", &b)
        ])
        .is_empty()
    );
    assert_eq!(
        links([("shop.xml", &unknown), ("b/common.pld", &b)]).len(),
        1
    );
}

#[test]
fn form_navigation_can_target_a_text_export() {
    let shop = Module::parse(r#"<FormModule Name="Shop"><Trigger Name="Open" TriggerText="OPEN_FORM('Orders');"/></FormModule>"#).unwrap();
    let orders = Module::parse(
        r#"DESCRIBE FRM50_IDFO
END
DEFINE FRM50_IDFO
BEGIN
  IDFOS_OID = 1
  IDFOS_NAM = <<"Orders">>
  IDFOS_TYP = 22
END"#,
    )
    .unwrap();
    let linked = links([("shop.xml", &shop), ("orders.fmt", &orders)]);
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].definition.kind, "FormModule");
}

#[test]
fn a_block_query_starts_with_a_keyword_and_can_select_multiple_columns() {
    let m = Module::parse(
        r#"<FormModule Name="Shop">
        <Block Name="Lines" QueryDataSourceName="SELECT id, label FROM products"/>
        </FormModule>"#,
    )
    .unwrap();
    assert_eq!(targets(&m, "Lines", Kind::Table), ["products"]);
}

#[test]
fn expression_from_does_not_end_the_select_list_or_create_tables() {
    let m = Module::parse(r#"<FormModule Name="Shop">
        <RecordGroup Name="Staff" RecordGroupQuery="SELECT EXTRACT(YEAR FROM hired), TRIM(BOTH ' ' FROM title), name FROM emp"/>
        </FormModule>"#).unwrap();
    assert_eq!(targets(&m, "Staff", Kind::Table), ["emp"]);
    assert_eq!(
        targets(&m, "Staff", Kind::Column),
        ["emp.hired", "emp.title", "emp.name"]
    );
}

#[test]
fn updates_in_loops_have_targets_while_row_locks_do_not() {
    let m = Module::parse(
        "procedure adjust is begin
        for i in 1 .. 5 loop update emp set sal = 0; end loop;
        forall i in 1 .. n update dept set budget = 1;
        select id from products for update of price, stock; end;",
    )
    .unwrap();
    assert_eq!(
        targets(&m, "adjust", Kind::Table),
        ["emp", "dept", "products"]
    );
    assert_eq!(
        targets(&m, "adjust", Kind::Column),
        ["emp.sal", "dept.budget", "products.id"]
    );
}

#[test]
fn grouping_parentheses_preserve_columns_and_exclude_parameters() {
    let m = Module::parse(
        "procedure totals(p_rate number) is begin
        select (sal), ((bonus)), (p_rate) into :a, :b, :c from emp where (active = 1); end;",
    )
    .unwrap();
    assert_eq!(
        targets(&m, "totals", Kind::Column),
        ["emp.sal", "emp.bonus", "emp.active"]
    );
}

#[test]
fn datetime_literals_and_extract_units_are_not_columns() {
    let m = Module::parse(r#"<FormModule Name="Shop">
        <RecordGroup Name="Dates" RecordGroupQuery="SELECT EXTRACT(YEAR FROM DATE '1998-03-07'), EXTRACT(HOUR FROM TIMESTAMP '1998-03-07 10:30:00'), EXTRACT(DAY FROM INTERVAL '2' DAY), EXTRACT(MONTH FROM hired) FROM emp"/>
        </FormModule>"#).unwrap();
    assert_eq!(targets(&m, "Dates", Kind::Table), ["emp"]);
    assert_eq!(targets(&m, "Dates", Kind::Column), ["emp.hired"]);
}

#[test]
fn arithmetic_and_reversed_comparisons_keep_columns_on_both_sides() {
    let m = Module::parse(
        "procedure totals(p_rate number) is begin
        select a + b, c - d, e * f, g / h, sal * p_rate, hired + INTERVAL '1' DAY
        from emp where 5 = emp_id and 10 <= bonus and 0 <> debt; end;",
    )
    .unwrap();
    assert_eq!(
        targets(&m, "totals", Kind::Column),
        [
            "emp.a",
            "emp.b",
            "emp.c",
            "emp.d",
            "emp.e",
            "emp.f",
            "emp.g",
            "emp.h",
            "emp.sal",
            "emp.hired",
            "emp.emp_id",
            "emp.bonus",
            "emp.debt"
        ]
    );
}

#[test]
fn wide_forms_keep_sibling_order_and_omit_every_trigger_body() {
    use swiftide_integrations::treesitter::{CodeOutliner, SupportedLanguages};

    let triggers = r#"<Trigger Name="Run" TriggerText="ping;"/>"#.repeat(10_000);
    let source = format!(
        r#"<FormModule Name="Shop"><Block Name="First"/>{triggers}<Block Name="Last"/></FormModule>"#
    );
    let outline = CodeOutliner::new(SupportedLanguages::OracleForms)
        .outline(&source)
        .unwrap();
    assert!(outline.starts_with(r#"<FormModule Name="Shop"><Block Name="First"/>"#));
    assert!(outline.ends_with(r#"<Block Name="Last"/></FormModule>"#));
    assert_eq!(outline.matches("<Trigger").count(), 10_000);
    assert!(!outline.contains("TriggerText"));
}

#[test]
fn cursor_parameters_only_hide_columns_in_the_cursor_query() {
    let m = Module::parse(
        "procedure loads is
        cursor items(item_id number) is select name from product where id = item_id;
        begin select item_id into :v from orders; end;",
    )
    .unwrap();
    assert_eq!(
        targets(&m, "loads", Kind::Column),
        ["product.name", "product.id", "orders.item_id"]
    );
}
