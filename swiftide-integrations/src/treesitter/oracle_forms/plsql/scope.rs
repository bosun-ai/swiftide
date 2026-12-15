//! Keep declaration visibility and source ownership together when entering a nested block.
use std::collections::{HashMap, HashSet};

use super::{Module, Token, dependencies, keyword};

#[derive(Default)]
struct Frame<'a> {
    owner: Option<usize>,
    declaring: bool,
    cases: usize,
    routines: HashMap<&'a str, usize>,
    variables: HashSet<&'a str>,
    cursors: HashSet<&'a str>,
}

#[derive(Default)]
pub(super) struct Scope<'a>(Vec<Frame<'a>>);

impl Scope<'_> {
    pub fn variable(&self, name: &str) -> bool {
        self.0.iter().rev().any(|f| f.variables.contains(name))
    }

    pub fn cursor(&self, name: &str) -> bool {
        self.0.iter().rev().any(|f| f.cursors.contains(name))
    }

    pub fn routine(&self, name: &str) -> Option<usize> {
        self.0
            .iter()
            .rev()
            .find_map(|f| f.routines.get(name).copied())
    }

    fn owner(&self) -> Option<usize> {
        self.0.last()?.owner
    }

    fn emit(&self, module: &mut Module, code: &[Token<'_>]) {
        if let Some(owner) = self.owner() {
            dependencies(module, owner, code, self);
        }
    }
}

fn parameters<'a>(frame: &mut Frame<'a>, header: &'a [Token<'_>]) {
    let mut depth = 0usize;
    for (i, t) in header.iter().enumerate() {
        match t.text {
            "(" => depth += 1,
            ")" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            _ if depth == 1 && t.identifier() && matches!(header[i - 1].text, "(" | ",") => {
                frame.variables.insert(&t.upper);
            }
            _ => {}
        }
    }
}

fn declaration<'a>(
    scope: &mut Scope<'a>,
    module: &mut Module,
    code: &'a [Token<'_>],
    existing: Option<usize>,
) {
    let package = code[0].upper == "PACKAGE";
    let at = 1 + usize::from(package && code.get(1).is_some_and(|t| t.upper == "BODY"));
    let Some(name) = code.get(at).filter(|t| t.identifier()) else {
        return;
    };
    let header = &code[at + 1..];
    let implemented = header
        .iter()
        .any(|t| matches!(t.upper.as_str(), "IS" | "AS"));
    let kind = match (code[0].upper.as_str(), implemented) {
        ("PACKAGE", _) => "Package",
        ("FUNCTION", true) => "Function",
        ("FUNCTION", false) => "FunctionDeclaration",
        (_, true) => "Procedure",
        (_, false) => "ProcedureDeclaration",
    };
    let owner = existing.unwrap_or_else(|| {
        let parent = scope.owner();
        let qualified = match parent {
            Some(i) => format!("{}.{}", module.definitions[i].name, name.text),
            None => name.text.to_owned(),
        };
        module.define(kind, qualified, name.span.clone(), parent)
    });
    if let Some(parent) = scope.0.last_mut() {
        parent
            .routines
            .insert(&name.upper, module.definitions[owner].span.start);
    }
    if implemented || package {
        let mut frame = Frame {
            owner: Some(owner),
            declaring: true,
            ..Frame::default()
        };
        if !package && header.first().is_some_and(|t| t.text == "(") {
            parameters(&mut frame, header);
        }
        scope.0.push(frame);
    }
}

pub(super) fn extract(module: &mut Module, root: Option<usize>, code: &[Token<'_>]) {
    // A PLD has no enclosing XML object, but its top-level declarations
    // are visible to their own bodies and to later routines in the library.
    let mut scope = Scope(vec![Frame {
        owner: root,
        ..Frame::default()
    }]);
    let mut start = 0;
    let mut in_cursor = false;
    for (i, t) in code.iter().enumerate() {
        let prev = i.checked_sub(1).map_or("", |j| code[j].upper.as_str());
        let next = code.get(i + 1).map_or("", |t| t.upper.as_str());
        match t.upper.as_str() {
            "PACKAGE" | "PROCEDURE" | "FUNCTION" => {
                scope.emit(module, &code[start..i]);
                let end = code[i..]
                    .iter()
                    .position(|t| t.text == ";")
                    .map_or(code.len(), |n| i + n);
                // An XML program unit already has an object definition.
                let existing =
                    root.filter(|&o| i == 0 && module.definitions[o].kind == "ProgramUnit");
                declaration(&mut scope, module, &code[i..end], existing);
                start = i;
            }
            "DECLARE" | "BEGIN" => {
                if t.upper == "BEGIN"
                    && let Some(frame) = scope.0.last_mut()
                    && frame.declaring
                {
                    frame.declaring = false;
                } else {
                    scope.emit(module, &code[start..i]);
                    scope.0.push(Frame {
                        owner: scope.owner(),
                        declaring: t.upper == "DECLARE",
                        ..Frame::default()
                    });
                    start = i;
                }
            }
            "CASE" if prev != "END" => {
                if let Some(frame) = scope.0.last_mut() {
                    frame.cases += 1;
                }
            }
            "END" if matches!(next, "IF" | "LOOP") => {}
            "END" => {
                // SQL CASE expressions end with a bare END. Only a CASE opened
                // in the current block can consume its terminator.
                if let Some(frame) = scope.0.last_mut()
                    && frame.cases > 0
                {
                    frame.cases -= 1;
                } else {
                    scope.emit(module, &code[start..i]);
                    scope.0.pop();
                    start = i;
                }
            }
            "CURSOR" if !in_cursor => {
                if let Some(frame) = scope.0.last_mut() {
                    frame.cursors.insert(next);
                }
                if let Some(header) = code.get(i + 2..)
                    && header.first().is_some_and(|t| t.text == "(")
                {
                    scope.emit(module, &code[start..i]);
                    let mut frame = Frame {
                        owner: scope.owner(),
                        ..Frame::default()
                    };
                    parameters(&mut frame, header);
                    scope.0.push(frame);
                    in_cursor = true;
                    start = i;
                }
            }
            ";" if in_cursor => {
                scope.emit(module, &code[start..i]);
                scope.0.pop();
                in_cursor = false;
                start = i + 1;
            }
            _ if matches!(prev, "DECLARE" | "IS" | "AS" | ";")
                && t.identifier()
                && !keyword(&t.upper)
                && code.get(i + 1).is_some_and(Token::identifier)
                && let Some(frame) = scope.0.last_mut()
                && frame.declaring =>
            {
                frame.variables.insert(&t.upper);
            }
            _ => {}
        }
    }
    scope.emit(module, &code[start..]);
}
