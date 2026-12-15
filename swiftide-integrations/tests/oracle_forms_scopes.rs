#![cfg(feature = "tree-sitter-oracle-forms")]

use swiftide_integrations::treesitter::oracle_forms::{Module, ReferenceKind as Kind};

#[test]
fn library_routines_shadow_forms_builtins_in_recursive_and_sibling_calls() {
    let module = Module::parse(
        "procedure open_form(name varchar2) is begin open_form('recursive'); end;
         procedure another is begin OPEN_FORM('sibling'); end;
         procedure outer_proc is
             procedure open_form(name varchar2) is begin null; end;
         begin open_form('nested'); end;",
    )
    .unwrap();
    let mut calls = module.references.iter().filter(|r| r.kind == Kind::Call);
    for expected in ["open_form", "open_form", "outer_proc.open_form"] {
        let local = module
            .definitions
            .iter()
            .find(|d| d.name == expected)
            .unwrap();
        assert_eq!(
            calls.next().unwrap().local_definition,
            Some(local.span.start)
        );
    }
    assert!(module.references.iter().all(|r| r.kind != Kind::Form));
}

#[test]
fn case_arms_can_contain_blocks_with_local_routines() {
    let module = Module::parse(
        "procedure p is begin
           case 1 when 1 then
             declare procedure helper is begin null; end;
             begin helper; end;
           end case;
           select case when flag = 1 then 1 else 0 end into :result from flags;
           finish_p;
         end;
         procedure q is begin finish_q; end;",
    )
    .unwrap();
    let calls: Vec<_> = module
        .references
        .iter()
        .filter(|r| r.kind == Kind::Call)
        .map(|r| (r.owner.as_str(), r.target.as_str()))
        .collect();
    assert_eq!(
        calls,
        [("p", "helper"), ("p", "finish_p"), ("q", "finish_q")]
    );
    assert!(
        module
            .definitions
            .iter()
            .any(|d| d.name == "q" && d.parent.is_none())
    );
}

fn targets(statement: &str, kind: Kind) -> Vec<String> {
    Module::parse(&format!("procedure run is begin {statement}; end;"))
        .unwrap()
        .references
        .into_iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.target)
        .collect()
}

#[test]
fn hierarchical_clauses_leave_the_table_name_visible() {
    for clause in [
        "CONNECT BY PRIOR emp.empno = emp.mgr",
        "START WITH emp.mgr IS NULL CONNECT BY PRIOR emp.empno = emp.mgr",
    ] {
        let query = format!("SELECT emp.ename FROM emp {clause}");
        assert!(targets(&query, Kind::Column).contains(&"emp.ename".to_owned()));
    }
}

#[test]
fn an_explicit_alias_hides_both_forms_of_the_table_name() {
    assert_eq!(
        targets("SELECT scott.emp.name, emp.id FROM SCOTT.EMP", Kind::Column),
        ["SCOTT.EMP.name", "SCOTT.EMP.id"]
    );
    assert_eq!(
        targets(
            "SELECT scott.emp.name, emp.id, e.sal FROM SCOTT.EMP e",
            Kind::Column
        ),
        ["SCOTT.EMP.sal"]
    );
}

#[test]
fn a_nested_select_cannot_assign_its_columns_to_the_update_target() {
    let update = "UPDATE emp e SET e.sal = (SELECT e.budget FROM dept e)";
    assert_eq!(targets(update, Kind::Table), ["emp", "dept"]);
    assert!(!targets(update, Kind::Column).contains(&"emp.budget".to_owned()));
    assert_eq!(
        targets("UPDATE emp e SET e.sal = e.bonus", Kind::Column),
        ["emp.sal", "emp.bonus"]
    );
}

#[test]
fn only_unquoted_identifiers_fold_to_uppercase() {
    assert_eq!(
        targets(r#"SELECT "E".id, "e".sal FROM emp e"#, Kind::Column),
        ["emp.id"]
    );
    assert_eq!(
        targets(r#"SELECT e.id FROM emp "E""#, Kind::Column),
        ["emp.id"]
    );
    assert_eq!(
        targets(r#"SELECT e.id, "e".sal FROM emp "e""#, Kind::Column),
        ["emp.sal"]
    );
    assert_eq!(
        targets(
            r#"SELECT scott."My.Table".id FROM "SCOTT"."My.Table""#,
            Kind::Column
        ),
        [r#""SCOTT"."My.Table".id"#]
    );
}

#[test]
fn a_join_condition_returns_to_the_enclosing_source_list() {
    let query = "SELECT c.id FROM a JOIN b ON a.id = NVL(b.id, b.alt), c";
    assert_eq!(targets(query, Kind::Table), ["a", "b", "c"]);
    assert_eq!(
        targets(query, Kind::Column),
        ["c.id", "a.id", "b.id", "b.alt"]
    );
}

#[test]
fn merge_actions_share_the_target_and_source_aliases() {
    let merge = "MERGE INTO emp e USING dept d ON (e.id = d.id)
        WHEN MATCHED THEN UPDATE SET e.sal = d.sal DELETE WHERE e.sal = 0
        WHEN NOT MATCHED THEN INSERT (id, sal) VALUES (d.id, d.sal)";
    assert_eq!(targets(merge, Kind::Table), ["emp", "dept"]);
    assert_eq!(
        targets(merge, Kind::Column),
        [
            "emp.id", "dept.id", "emp.sal", "dept.sal", "emp.sal", "emp.id", "emp.sal", "dept.id",
            "dept.sal"
        ]
    );
    let nested = "MERGE INTO emp e USING (SELECT e.id FROM dept e) d ON (e.id = d.id)
        WHEN MATCHED THEN UPDATE SET e.sal = 1";
    assert_eq!(targets(nested, Kind::Table), ["emp", "dept"]);
    assert!(targets(nested, Kind::Column).is_empty());
}

#[test]
fn merge_unqualified_targets_are_distinct_from_ambiguous_values() {
    let merge = r#"MERGE INTO hr.emp e USING dept d ON (e.id = d.id)
        WHEN MATCHED THEN UPDATE SET bonus = COALESCE(d.sal, base), "Pay" = amount
        WHEN NOT MATCHED THEN INSERT (id, bonus) VALUES (d.id, amount)"#;
    assert_eq!(
        targets(merge, Kind::Column),
        [
            "hr.emp.id",
            "dept.id",
            "hr.emp.bonus",
            "dept.sal",
            r#"hr.emp."Pay""#,
            "hr.emp.id",
            "hr.emp.bonus",
            "dept.id"
        ]
    );
}
