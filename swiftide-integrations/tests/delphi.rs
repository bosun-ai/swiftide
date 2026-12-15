#![cfg(feature = "tree-sitter")]

use swiftide_integrations::treesitter::SupportedLanguages;

#[test]
fn delphi_is_opt_in() {
    assert_eq!(
        "Delphi".parse::<SupportedLanguages>().is_ok(),
        cfg!(feature = "tree-sitter-delphi")
    );
}

#[cfg(feature = "tree-sitter-delphi")]
#[test]
fn a_unit_exposes_its_methods_and_external_dependencies() {
    use swiftide_integrations::treesitter::{CodeOutliner, CodeParser, CodeSplitter};

    let language = "delphi".parse::<SupportedLanguages>().unwrap();
    assert_eq!(language.file_extensions(), ["pas", "dpr", "dpk", "lpr"]);
    let source = "unit Storage;
interface
uses SysUtils;
type TStore = class(TBase)
  procedure Save;
end;
implementation
procedure TStore.Save;
begin
  Persist(1);
  Flush;
end;
end.";
    let tree = CodeParser::from_language(language).parse(source).unwrap();
    let symbols = tree.references_and_definitions().unwrap();
    assert_eq!(symbols.definitions, ["Save", "Storage", "TStore"]);
    assert_eq!(
        symbols.references,
        ["Flush", "Persist", "SysUtils", "TBase"]
    );
    let outline = CodeOutliner::new(language).outline(source).unwrap();
    assert!(outline.contains("procedure TStore.Save;"));
    assert!(!outline.contains("Persist"));
    assert_eq!(
        CodeSplitter::new(language).split(source).unwrap().concat(),
        source
    );
}

#[cfg(feature = "tree-sitter-delphi")]
#[test]
fn a_program_can_call_a_local_routine_with_different_casing() {
    use swiftide_integrations::treesitter::CodeParser;
    let source = "program Shop; uses System.SysUtils; procedure Save; begin Logger.Info('saved'); end; begin SAVE; end.";
    let tree = CodeParser::from_language(SupportedLanguages::Delphi)
        .parse(source)
        .unwrap();
    let symbols = tree.references_and_definitions().unwrap();
    assert_eq!(symbols.definitions, ["Save", "Shop"]);
    assert_eq!(symbols.references, ["Info", "System.SysUtils"]);
}
