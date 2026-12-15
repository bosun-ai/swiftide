//! Static cross-file links. Resolution takes only the exports supplied by the caller.
use std::collections::{HashMap, HashSet};

use super::{Definition, Module, Reference, ReferenceKind as Kind};

#[derive(Debug)]
pub struct Link<'a> {
    pub source_file: &'a str,
    pub reference: &'a Reference,
    pub target_file: &'a str,
    pub definition: &'a Definition,
}

/// Connect XML and FRM50 forms, XML menus and calls into attached PLD libraries.
/// FRM50 program units do not expose routine signatures or executable bodies.
/// Paths distinguish exports. An absent, computed or ambiguous target stays unresolved.
pub fn links<'a>(exports: impl IntoIterator<Item = (&'a str, &'a Module)>) -> Vec<Link<'a>> {
    let exports: Vec<_> = exports.into_iter().collect();
    let mut index = HashMap::new();
    let mut libraries = Libraries::default();
    for &(file, module) in &exports {
        let packages: HashSet<_> = module
            .definitions
            .iter()
            .filter(|d| d.kind == "Package")
            .map(|d| d.span.start)
            .collect();
        if file.to_ascii_lowercase().ends_with(".pld") {
            libraries.insert(file);
        }
        for definition in &module.definitions {
            let kind = match definition.kind.as_str() {
                "FormModule" => Kind::Form,
                "MenuModule" => Kind::MenuModule,
                "Procedure" | "Function"
                    if definition.parent.is_none_or(|p| packages.contains(&p)) =>
                {
                    Kind::Call
                }
                _ => continue,
            };
            index
                .entry((kind, definition.name.to_ascii_uppercase()))
                .or_insert_with(Vec::new)
                .push((file, definition));
        }
    }

    let mut links = Vec::new();
    for (source_file, module) in exports {
        let local: HashSet<_> = module
            .definitions
            .iter()
            .filter(|d| {
                d.kind == "ProgramUnit"
                    || d.parent.is_none()
                        && matches!(d.kind.as_str(), "Function" | "Procedure" | "Package")
            })
            .map(|d| d.name.to_ascii_uppercase())
            .collect();
        let attached: HashSet<_> = module
            .references
            .iter()
            .filter(|r| r.kind == Kind::Library)
            .filter_map(|r| libraries.resolve(&r.target))
            .collect();
        for reference in &module.references {
            if !matches!(reference.kind, Kind::Form | Kind::MenuModule | Kind::Call) {
                continue;
            }
            let target = reference.target.to_ascii_uppercase();
            if reference.kind == Kind::Call
                && (reference.local_definition.is_some()
                    || local.contains(&target)
                    || target
                        .split_once('.')
                        .is_some_and(|(package, _)| local.contains(package)))
            {
                continue;
            }
            let Some(matches) = index.get(&(reference.kind, target)) else {
                continue;
            };
            let mut candidates = matches.iter().copied().filter(|(file, _)| {
                *file != source_file && (reference.kind != Kind::Call || attached.contains(file))
            });
            if let Some((target_file, definition)) = candidates.next()
                && candidates.next().is_none()
            {
                links.push(Link {
                    source_file,
                    reference,
                    target_file,
                    definition,
                });
            }
        }
    }
    links
}

// Index exports even if they contain no matching routine. An attachment has to
// identify one library before any of its routines can be considered.
#[derive(Default)]
struct Libraries<'a> {
    by_name: HashMap<String, Vec<(String, &'a str)>>,
}

impl<'a> Libraries<'a> {
    fn insert(&mut self, file: &'a str) {
        let path = library_path(file);
        let name = path.rsplit('/').next().unwrap_or_default();
        self.by_name
            .entry(name.to_owned())
            .or_default()
            .push((path, file));
    }

    fn resolve(&self, attachment: &str) -> Option<&'a str> {
        let path = library_path(attachment);
        let files = self.by_name.get(path.rsplit('/').next()?)?;
        let mut matches = files.iter().filter(|(candidate, _)| {
            !path.contains('/')
                || *candidate == path
                || candidate
                    .strip_suffix(&path)
                    .is_some_and(|prefix| prefix.ends_with('/'))
        });
        let (_, file) = matches.next()?;
        matches.next().is_none().then_some(*file)
    }
}

fn library_path(file: &str) -> String {
    let path = file.replace('\\', "/").to_ascii_uppercase();
    let path = path.strip_prefix("./").unwrap_or(&path);
    path.strip_suffix(".PLL")
        .or_else(|| path.strip_suffix(".PLD"))
        .unwrap_or(path)
        .to_owned()
}
