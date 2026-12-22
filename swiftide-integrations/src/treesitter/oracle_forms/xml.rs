use super::{Module, ReferenceKind as Kind, plsql, source::Source};
use tree_sitter::Node;

pub(super) fn is_body(node: Node<'_>, source: &str) -> bool {
    node.kind() == "Attribute"
        && node.named_child(0).is_some_and(|key| {
            matches!(
                &source[key.byte_range()],
                "ProgramUnitText" | "TriggerText" | "MenuItemCode"
            )
        })
}

pub(super) fn extract(root: Node<'_>, source: &str) -> Module {
    let mut module = Module::default();
    let mut scope = Vec::new();
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        if node.kind() == "element" {
            let parent = scope.last().copied().flatten();
            scope.push(element(&mut module, node, source, parent));
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.node().kind() == "element" {
                scope.pop();
            }
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    module
}

fn element(
    module: &mut Module,
    node: Node<'_>,
    source: &str,
    parent: Option<usize>,
) -> Option<usize> {
    let tag = node.named_child(0)?;
    let kind = source[tag.named_child(0)?.byte_range()]
        .rsplit(':')
        .next()?;
    if parent.is_none() && !matches!(kind, "FormModule" | "MenuModule" | "ObjectLibrary") {
        return None;
    }
    let mut cursor = tag.walk();
    let attributes: Vec<_> = tag
        .named_children(&mut cursor)
        .filter(|attr| attr.kind() == "Attribute")
        .filter_map(|attr| {
            let key = &source[attr.named_child(0)?.byte_range()];
            let value = attr.named_child(1)?.byte_range();
            let raw = source.get(value.start + 1..value.end.saturating_sub(1))?;
            (!raw.is_empty()).then(|| (key, Source::attribute(raw, value.start + 1)))
        })
        .collect();

    let find = |name| attributes.iter().find(|(k, _)| *k == name).map(|(_, v)| v);
    let Some(name) = find("Name") else {
        return parent;
    };
    let qualified = match (kind, parent) {
        ("Trigger" | "Item" | "MenuItem", Some(i)) => {
            format!("{}.{}", module.definitions[i].name, name.text)
        }
        _ => name.text.to_string(),
    };
    let owner = module.define(kind, qualified, name.range(), parent);
    for (key, value) in &attributes {
        let target = value.text.as_ref();
        let relation = match *key {
            "QueryDataSourceName" => {
                plsql::sources(module, owner, value);
                continue;
            }
            "DMLDataName" => Kind::Table,
            "LibraryLocation" => Kind::Library,
            "ParentModule" => Kind::ObjectLibrary,
            "MenuModule" if !target.eq_ignore_ascii_case("DEFAULT&SMARTBAR") => Kind::MenuModule,
            "SubMenuName" | "MainMenu" => Kind::Menu,
            "InsertProcedureName"
            | "UpdateProcedureName"
            | "DeleteProcedureName"
            | "SummaryFunction" => Kind::Call,
            "DetailBlock" => Kind::Block,
            "RecordGroupName" => Kind::RecordGroup,
            "LOVName" | "LovName" => Kind::Lov,
            "SummaryItemName" => {
                let block = find("SummaryBlockName")
                    .map(|v| v.text.as_ref())
                    .or_else(|| parent.map(|i| module.definitions[i].name.as_str()));
                let item = match block {
                    Some(b) if !target.contains('.') => format!("{b}.{target}"),
                    _ => target.to_owned(),
                };
                module.refer(owner, Kind::Summary, &item, value.range());
                continue;
            }
            "TriggerText" | "ProgramUnitText" | "MenuItemCode" | "Formula" | "RecordGroupQuery"
            | "JoinCondition" => {
                plsql::body(module, owner, value, *key == "JoinCondition");
                continue;
            }
            _ => continue,
        };
        module.refer(owner, relation, target, value.range());
    }
    Some(owner)
}
