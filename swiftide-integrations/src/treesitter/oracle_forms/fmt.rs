use super::Module;
use std::collections::HashMap;

// FRM50_IDFO object types, also used by fmt_parse (src/go/fmt_parse.go).
// A program unit does not identify a callable PLD implementation.
const ITEM: &str = "30";
const TRIGGER: &str = "68";

fn object_kind(code: &str) -> &str {
    match code {
        "22" => "FormModule",
        "7" => "Block",
        ITEM => "Item",
        "58" => "ProgramUnit",
        TRIGGER => "Trigger",
        "78" => "Window",
        "11" => "Canvas",
        _ => code,
    }
}

// FRM50 text exports put names and parent IDs in object records. Leave binary
// property payloads alone. They require a separate version-specific decoder.
pub(super) fn objects(source: &str) -> Module {
    let mut module = Module::default();
    let mut parents: HashMap<&str, usize> = HashMap::new();
    let mut lines = source.split_inclusive('\n').scan(0, |offset, line| {
        let start = *offset;
        *offset += line.len();
        Some((start, line))
    });
    while let Some((_, line)) = lines.next() {
        if line
            .strip_prefix("DEFINE")
            .is_none_or(|s| s.trim() != "FRM50_IDFO")
        {
            continue;
        }
        let (mut id, mut parent, mut kind, mut name) = ("", "", "", "");
        let mut start = 0;
        for (offset, field) in lines.by_ref().take_while(|(_, line)| line.trim() != "END") {
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "IDFOS_OID" => id = value,
                "IDFOS_POI" => parent = value,
                "IDFOS_TYP" => kind = object_kind(value),
                "IDFOS_NAM" => {
                    start = offset + field.trim_end().len() - value.len() + 3;
                    name = value
                        .strip_prefix("<<\"")
                        .and_then(|v| v.strip_suffix("\">>"))
                        .unwrap_or_default();
                }
                _ => {}
            }
        }
        if id.is_empty() || name.is_empty() {
            continue;
        }
        let parent = parents.get(parent).copied();
        let qualified = match (kind, parent) {
            ("Item" | "Trigger", Some(i)) => format!("{}.{name}", module.definitions[i].name),
            _ => name.to_owned(),
        };
        let span = start..start + name.len();
        let index = module.define(kind, qualified, span, parent);
        parents.insert(id, index);
    }
    module
}
