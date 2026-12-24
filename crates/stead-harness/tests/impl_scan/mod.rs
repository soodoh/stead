//! Finds the types in `src` that implement a trait, for the tests that have to list them all.

use std::any::type_name;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};

/// The names of the types in `src` that implement each of `traits`. `listed_in` is the test
/// that lists them, for the messages.
pub fn implementors<const N: usize>(traits: [&str; N], listed_in: &str) -> [BTreeSet<String>; N] {
    let mut scan = Scan {
        traits,
        listed_in,
        found: std::array::from_fn(|_| BTreeSet::new()),
    };
    scan.dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    scan.found
}

/// The name of a type as [`implementors`] has it: without its modules and type parameters.
pub fn name_of<T>() -> String {
    let name = type_name::<T>().split('<').next().unwrap();
    name.rsplit("::").next().unwrap().to_owned()
}

struct Scan<'a, const N: usize> {
    traits: [&'a str; N],
    listed_in: &'a str,
    found: [BTreeSet<String>; N],
}

impl<const N: usize> Scan<'_, N> {
    fn dir(&mut self, dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                self.dir(&path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let text = fs::read_to_string(&path).unwrap();
                let file = syn::parse_file(&text)
                    .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
                self.visit_file(&file);
            }
        }
    }
}

impl<'ast, const N: usize> Visit<'ast> for Scan<'_, N> {
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if let Some((implemented, _)) = &node.trait_ {
            let implemented = &implemented.segments.last().unwrap().ident;
            if let Some(index) = self.traits.iter().position(|name| implemented == name) {
                let syn::Type::Path(of) = &*node.self_ty else {
                    panic!("{implemented} is implemented for a type without a name");
                };
                let name = of.path.segments.last().unwrap().ident.to_string();
                // The lists tell types apart by their names alone.
                assert!(
                    self.found[index].insert(name.clone()),
                    "{implemented} is implemented for two types named {name}: rename one"
                );
            }
        }
        visit::visit_item_impl(self, node);
    }

    // The scan can't see into macros, or follow a trait that was renamed.
    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let tokens = node.tokens.to_string();
        // Whole words, so that a type such as `PiAdapter` isn't taken for the trait `Adapter`.
        let has = |word: &str| {
            let mut words = tokens.split(|c: char| !c.is_alphanumeric() && c != '_');
            words.any(|found| found == word)
        };
        assert!(
            !(has("impl") && self.traits.iter().any(|name| has(name))),
            "write these impls outside macros, so that {} finds them: {tokens}",
            self.listed_in
        );
    }

    fn visit_use_rename(&mut self, node: &'ast syn::UseRename) {
        assert!(
            node.rename == "_" || !self.traits.iter().any(|name| node.ident == name),
            "don't rename {}, so that {} finds its impls",
            node.ident,
            self.listed_in
        );
    }
}
