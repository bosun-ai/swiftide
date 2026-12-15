//! Language-independent code parsing and symbol extraction.
use anyhow::Result;
use swiftide_core::indexing::{Metadata, TextNode};

use super::{
    SupportedLanguages,
    metadata_refs_defs_code::{NAME_DEFINITIONS, NAME_REFERENCES},
    support::{LanguageSupport, ParsedSource},
};

#[derive(Debug)]
pub struct CodeParser {
    support: &'static dyn LanguageSupport,
}

impl CodeParser {
    pub fn from_language(language: SupportedLanguages) -> Self {
        Self {
            support: language.support(),
        }
    }

    /// Parses source using the selected language.
    ///
    /// # Errors
    /// Returns an error if the parser cannot be initialized or cannot read the source.
    pub fn parse<'a>(&self, code: &'a str) -> Result<CodeTree<'a>> {
        self.support.parse(code)
    }

    pub(super) fn annotate(&self, node: &mut TextNode) -> Result<()> {
        if self.support.has_symbols(node) && node.metadata.matches_text(&node.chunk) {
            return Ok(());
        }
        let metadata = self.parse(&node.chunk)?.source.metadata()?;
        // A child can inherit names even when it contains no symbols of its own.
        node.metadata.remove(NAME_DEFINITIONS);
        node.metadata.remove(NAME_REFERENCES);
        node.metadata.extend(metadata);
        if self.support.has_symbols(node) {
            node.metadata.bind_to_text(&node.chunk);
        }
        Ok(())
    }
}

/// A queryable representation of source code.
pub struct CodeTree<'a> {
    source: Box<dyn ParsedSource + 'a>,
}

pub struct ReferencesAndDefinitions {
    pub references: Vec<String>,
    pub definitions: Vec<String>,
}

impl ReferencesAndDefinitions {
    pub(super) fn write_to(&self, metadata: &mut Metadata) {
        for (key, values) in [
            (NAME_REFERENCES, &self.references),
            (NAME_DEFINITIONS, &self.definitions),
        ] {
            if !values.is_empty() {
                metadata.insert(key, values.join(","));
            }
        }
    }
}

impl<'a> CodeTree<'a> {
    pub(super) fn new(source: impl ParsedSource + 'a) -> Self {
        Self {
            source: Box::new(source),
        }
    }

    /// Returns unique references and definitions according to the language's scoping rules.
    ///
    /// # Errors
    /// Returns an error if symbol extraction is unavailable or a query fails.
    pub fn references_and_definitions(&self) -> Result<ReferencesAndDefinitions> {
        self.source.symbols()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parsing_on_rust() {
        let parser = CodeParser::from_language(SupportedLanguages::Rust);
        let code = r#"
        use std::io;

        fn main() {
            println!("Hello, world!");
        }
        "#;
        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.references, vec!["println"]);

        assert_eq!(result.definitions, vec!["main"]);
    }

    #[test]
    fn test_parsing_on_solidity() {
        let parser = CodeParser::from_language(SupportedLanguages::Solidity);
        let code = r"
        pragma solidity ^0.8.0;

        contract MyContract {
            function myFunction() public {
                emit MyEvent();
            }
        }
        ";
        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.references, vec!["MyEvent"]);
        assert_eq!(result.definitions, vec!["MyContract", "myFunction"]);
    }

    #[test]
    fn test_parsing_on_ruby() {
        let parser = CodeParser::from_language(SupportedLanguages::Ruby);
        let code = r#"
        class A < Inheritance
          include ActuallyAlsoInheritance

          def a
            puts "A"
          end
        end
        "#;

        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(
            result.references,
            ["ActuallyAlsoInheritance", "Inheritance", "include", "puts",]
        );

        assert_eq!(result.definitions, ["A", "a"]);
    }

    #[test]
    fn test_parsing_python() {
        // test with a python class and list comprehension
        let parser = CodeParser::from_language(SupportedLanguages::Python);
        let code = r#"
        class A:
            def __init__(self):
                self.a = [x for x in range(10)]

        def hello_world():
            print("Hello, world!")
        "#;
        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.references, ["print", "range"]);
        assert_eq!(result.definitions, vec!["A", "hello_world"]);
    }

    #[cfg(feature = "tree-sitter-c-sharp")]
    #[test]
    fn test_parsing_on_c_sharp() {
        let parser = CodeParser::from_language(SupportedLanguages::CSharp);
        let code = r#"
        public class Greeter
        {
            public void SayHello()
            {
                System.Console.WriteLine("Hello, world!");
            }
        }
        "#;

        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();

        assert_eq!(result.references, vec!["WriteLine"]);
        assert_eq!(result.definitions, vec!["Greeter", "SayHello"]);
    }

    #[cfg(feature = "tree-sitter-c-sharp")]
    #[test]
    fn c_sharp_finds_file_scoped_types_and_calls_without_receivers() {
        let parser = CodeParser::from_language(SupportedLanguages::CSharp);
        let source = "namespace Shop.Orders;
            public record Item(string Id);
            public class Cart {
                public int Count { get; set; }
                public Cart() { Validate(); logger?.Log(); items?.Map<Item>(); }
                public void Save() => Submit<Item>();
            }";
        let symbols = parser
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(
            symbols.definitions,
            ["Cart", "Count", "Item", "Save", "Shop.Orders"]
        );
        assert_eq!(symbols.references, ["Log", "Map", "Submit", "Validate"]);
    }

    #[test]
    fn test_parsing_on_typescript() {
        let parser = CodeParser::from_language(SupportedLanguages::Typescript);
        let code = r#"
        function Test() {
            console.log("Hello, TypeScript!");
            otherThing();
        }

        class MyClass {
            constructor() {
                let local = 5;
                this.myMethod();
            }

            myMethod() {
                console.log("Hello, TypeScript!");
            }
        }
        "#;

        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.definitions, vec!["MyClass", "Test", "myMethod"]);
        assert_eq!(result.references, vec!["log", "otherThing"]);
    }

    #[test]
    fn test_parsing_on_javascript() {
        let parser = CodeParser::from_language(SupportedLanguages::Javascript);
        let code = r#"
        function Test() {
            console.log("Hello, JavaScript!");
            otherThing();
        }
        class MyClass {
            constructor() {
                let local = 5;
                this.myMethod();
            }
            myMethod() {
                console.log("Hello, JavaScript!");
            }
        }
        "#;
        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.definitions, vec!["MyClass", "Test", "myMethod"]);
        assert_eq!(result.references, vec!["log", "otherThing"]);
    }

    #[test]
    fn test_parsing_on_java() {
        let parser = CodeParser::from_language(SupportedLanguages::Java);
        let code = r#"
        public class Hello {
            public static void main(String[] args) {
                System.out.printf("Hello %s!%n", args[0]);
            }
        }
        "#;
        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.definitions, vec!["Hello", "main"]);
        assert_eq!(result.references, vec!["printf"]);
    }

    #[test]
    fn test_parsing_on_java_enum() {
        let parser = CodeParser::from_language(SupportedLanguages::Java);
        let code = r"
        enum Material {
            DENIM,
            CANVAS,
            SPANDEX_3_PERCENT
        }

        class Person {


          Person(string name) {
            this.name = name;

            this.pants = new Pants<Pocket>();
          }

          String getName() {
            a = this.name;
            b = new one.two.Three();
            c = Material.DENIM;
          }
        }
        ";
        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.definitions, vec!["Material", "Person", "getName"]);
        assert!(result.references.is_empty());
    }

    #[test]
    fn test_parsing_go() {
        let parser = CodeParser::from_language(SupportedLanguages::Go);
        // hello world go with struct
        let code = r"
        package main

        type Person struct {
            name string
            age int
        }

        func main() {
            p := Person{name: 'John', age: 30}
            fmt.Println(p)
        }
        ";

        let tree = parser.parse(code).unwrap();
        let result = tree.references_and_definitions().unwrap();
        assert_eq!(result.references, vec!["Println", "int", "string"]);
        assert_eq!(result.definitions, vec!["Person", "main"]);
    }
}
