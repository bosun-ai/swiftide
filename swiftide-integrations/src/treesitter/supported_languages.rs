//! This module defines the supported programming languages for the Swiftide project and provides
//! utility functions for mapping these languages to their respective file extensions and
//! tree-sitter language objects.
//!
//! The primary purpose of this module is to facilitate the recognition and handling of different
//! programming languages by mapping file extensions and converting language enums to tree-sitter
//! language objects for accurate parsing and syntax analysis.
//!
//! # Supported Languages
//! - Rust
//! - Typescript
//! - Python
//! - Ruby
//! - Javascript
//! - Solidity

use std::hash::Hash;
#[allow(unused_imports)]
pub use std::str::FromStr as _;

use serde::{Deserialize, Serialize};

/// Enum representing the supported programming languages in the Swiftide project.
///
/// This enum is used to map programming languages to their respective file extensions and
/// tree-sitter language objects. The `EnumString` and `Display` macros from the `strum_macros`
/// crate are used to provide string conversion capabilities. The `ascii_case_insensitive` attribute
/// allows for case-insensitive string matching.
#[derive(
    Debug,
    PartialEq,
    Eq,
    Clone,
    Copy,
    Deserialize,
    Serialize,
    strum_macros::EnumString,
    strum_macros::Display,
    strum_macros::EnumIter,
    strum_macros::AsRefStr,
)]
#[strum(ascii_case_insensitive)]
#[non_exhaustive]
pub enum SupportedLanguages {
    #[serde(alias = "rust")]
    Rust,
    #[serde(alias = "typescript")]
    Typescript,
    #[serde(alias = "python")]
    Python,
    #[serde(alias = "ruby")]
    Ruby,
    #[serde(alias = "javascript")]
    Javascript,
    #[serde(alias = "java")]
    Java,
    #[serde(alias = "go")]
    Go,
    #[cfg(feature = "tree-sitter-c-sharp")]
    #[serde(rename = "c-sharp", alias = "csharp", alias = "c#", alias = "C#")]
    #[strum(
        serialize = "csharp",
        serialize = "c-sharp",
        serialize = "c#",
        serialize = "C#",
        to_string = "c-sharp"
    )]
    CSharp,
    #[serde(alias = "solidity")]
    Solidity,
    /// COBOL programs and copybooks. The raw grammar expects fixed source columns.
    /// Use [`CodeParser`](super::CodeParser) to handle free source and format directives.
    #[cfg(feature = "tree-sitter-cobol")]
    #[serde(alias = "cobol", alias = "COBOL")]
    Cobol,
    #[serde(alias = "c")]
    C,
    #[serde(alias = "cpp", alias = "c++", alias = "C++", rename = "C++")]
    #[strum(
        serialize = "c++",
        serialize = "cpp",
        serialize = "Cpp",
        to_string = "C++"
    )]
    Cpp,
    /// Delphi units, packages and programs.
    #[cfg(feature = "tree-sitter-delphi")]
    #[serde(alias = "delphi")]
    Delphi,
    #[serde(alias = "elixir")]
    Elixir,
    /// Oracle Forms XML, PLD library source and FRM50 text object names.
    /// The raw Tree-sitter grammar handles XML. Use [`CodeParser`](super::CodeParser) for text
    /// exports.
    #[cfg(feature = "tree-sitter-oracle-forms")]
    #[serde(rename = "oracle-forms", alias = "OracleForms", alias = "oracleforms")]
    #[strum(
        serialize = "oracle-forms",
        serialize = "OracleForms",
        to_string = "oracle-forms"
    )]
    OracleForms,
    #[serde(alias = "html", alias = "Html")]
    HTML,
    #[serde(alias = "php", alias = "PHP", alias = "Php")]
    PHP,
    #[cfg(feature = "tree-sitter-perl")]
    #[serde(alias = "perl")]
    Perl,
}

impl Hash for SupportedLanguages {
    /// Implements the `Hash` trait for `SupportedLanguages`.
    ///
    /// This allows instances of `SupportedLanguages` to be used as keys in hash maps and sets.
    ///
    /// # Parameters
    /// - `state`: The mutable state to which the hash is added.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

impl SupportedLanguages {
    /// Returns the file extensions associated with the supported language.
    pub fn file_extensions(&self) -> &[&str] {
        self.support().syntax().extensions
    }

    pub(super) fn support(self) -> &'static dyn super::support::LanguageSupport {
        use super::{queries, syntax::TreeSitter};

        match self {
            Self::Rust => &queries::rust::SUPPORT,
            Self::Python => &queries::python::SUPPORT,
            Self::Typescript => &queries::typescript::SUPPORT,
            Self::Javascript => &queries::javascript::SUPPORT,
            Self::Ruby => &queries::ruby::SUPPORT,
            Self::Java => &queries::java::SUPPORT,
            Self::Go => &queries::go::SUPPORT,
            #[cfg(feature = "tree-sitter-c-sharp")]
            Self::CSharp => &queries::csharp::SUPPORT,
            Self::Solidity => &queries::solidity::SUPPORT,
            #[cfg(feature = "tree-sitter-cobol")]
            Self::Cobol => &super::cobol::Cobol,
            Self::C => &TreeSitter {
                grammar: || tree_sitter_c::LANGUAGE.into(),
                extensions: &["c", "h", "o"],
                queries: None,
                omit: None,
            },
            Self::Cpp => &TreeSitter {
                grammar: || tree_sitter_cpp::LANGUAGE.into(),
                extensions: &["c", "h", "o", "cc", "cpp"],
                queries: None,
                omit: None,
            },
            #[cfg(feature = "tree-sitter-delphi")]
            Self::Delphi => &queries::delphi::SUPPORT,
            Self::Elixir => &TreeSitter {
                grammar: || tree_sitter_elixir::LANGUAGE.into(),
                extensions: &["ex", "exs"],
                queries: None,
                omit: None,
            },
            #[cfg(feature = "tree-sitter-oracle-forms")]
            Self::OracleForms => &super::oracle_forms::OracleForms,
            Self::HTML => &TreeSitter {
                grammar: || tree_sitter_html::LANGUAGE.into(),
                extensions: &["html", "htm", "xhtml"],
                queries: None,
                omit: None,
            },
            Self::PHP => &TreeSitter {
                grammar: || tree_sitter_php::LANGUAGE_PHP.into(),
                extensions: &["php"],
                queries: None,
                omit: None,
            },
            #[cfg(feature = "tree-sitter-perl")]
            Self::Perl => &TreeSitter {
                grammar: || ts_parser_perl::LANGUAGE.into(),
                extensions: &["pm", "pl", "t"],
                queries: None,
                omit: None,
            },
        }
    }
}

impl From<SupportedLanguages> for tree_sitter::Language {
    fn from(language: SupportedLanguages) -> Self {
        (language.support().syntax().grammar)()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    pub use strum::IntoEnumIterator as _;

    /// Tests the case-insensitive string conversion for `SupportedLanguages`.
    #[test]
    fn test_supported_languages_from_str() {
        assert_eq!(
            SupportedLanguages::from_str("rust"),
            Ok(SupportedLanguages::Rust)
        );
        assert_eq!(
            SupportedLanguages::from_str("typescript"),
            Ok(SupportedLanguages::Typescript)
        );
        assert_eq!(
            SupportedLanguages::from_str("java"),
            Ok(SupportedLanguages::Java)
        );
    }

    /// Tests the case-insensitive string conversion for `SupportedLanguages` with different casing.
    #[test]
    fn test_supported_languages_from_str_case_insensitive() {
        assert_eq!(
            SupportedLanguages::from_str("Rust"),
            Ok(SupportedLanguages::Rust)
        );
        assert_eq!(
            SupportedLanguages::from_str("TypeScript"),
            Ok(SupportedLanguages::Typescript)
        );

        assert_eq!(
            SupportedLanguages::from_str("Java"),
            Ok(SupportedLanguages::Java)
        );
        assert_eq!(
            SupportedLanguages::from_str("C++"),
            Ok(SupportedLanguages::Cpp)
        );
        assert_eq!(
            SupportedLanguages::from_str("cpp"),
            Ok(SupportedLanguages::Cpp)
        );

        assert_eq!(
            SupportedLanguages::from_str("elixir"),
            Ok(SupportedLanguages::Elixir)
        );
    }

    #[cfg(feature = "tree-sitter-perl")]
    #[test]
    fn test_perl_is_parsed_by_name_and_extension() {
        assert_eq!(
            SupportedLanguages::from_str("perl"),
            Ok(SupportedLanguages::Perl)
        );
        assert_eq!(
            SupportedLanguages::Perl.file_extensions(),
            &["pm", "pl", "t"]
        );

        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&SupportedLanguages::Perl.into())
            .expect("Perl grammar loads");
        let tree = parser
            .parse("package Foo;\nsub bar { return 1 }\n1;\n", None)
            .expect("Perl source parses");
        assert!(!tree.root_node().has_error());
    }

    #[test]
    fn c_sharp_aliases_require_the_grammar() {
        for name in ["C-Sharp", "csharp", "C#", "c#"] {
            let language = name.parse::<SupportedLanguages>();
            #[cfg(feature = "tree-sitter-c-sharp")]
            {
                assert_eq!(language, Ok(SupportedLanguages::CSharp));
                assert_eq!(SupportedLanguages::CSharp.file_extensions(), ["cs", "csx"]);
            }
            #[cfg(not(feature = "tree-sitter-c-sharp"))]
            assert!(language.is_err());
        }
    }

    #[test]
    fn test_serialize_and_deserialize_for_supported_languages() {
        for lang in SupportedLanguages::iter() {
            let val = serde_json::to_string(&lang).unwrap();

            assert_eq!(
                serde_json::to_string(&lang).unwrap(),
                format!("\"{lang}\""),
                "Failed to serialize {lang}"
            );
            assert_eq!(
                serde_json::from_str::<SupportedLanguages>(&val).unwrap(),
                lang,
                "Failed to deserialize {lang}"
            );
            assert_eq!(
                serde_json::from_str::<SupportedLanguages>(&val.to_lowercase()).unwrap(),
                lang,
                "Failed to deserialize lowercase {lang}"
            );
        }
    }
}
