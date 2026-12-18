//! Directed import graph used for reachability and dependency pruning.

use std::collections::{HashMap, HashSet};

use tower_lsp_server::ls_types::Uri;

/// A directed graph of direct import relationships.
///
/// An edge `source -> target` means `source` imports `target`. Edges are
/// direct rather than transitive, and cycles are allowed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportGraph {
    imports: HashMap<Uri, Vec<Uri>>,
}

impl ImportGraph {
    /// Replaces `source`'s direct imports with `targets`.
    pub fn set_imports(&mut self, source: Uri, targets: Vec<Uri>) {
        self.imports.insert(source, targets);
    }

    /// Removes `source` and its outgoing import edges.
    pub fn remove(&mut self, source: &Uri) {
        self.imports.remove(source);
    }

    /// The direct imports of `source`.
    pub fn imports_of(&self, source: &Uri) -> &[Uri] {
        self.imports.get(source).map_or(&[], Vec::as_slice)
    }

    /// Every recorded import target.
    pub fn targets(&self) -> impl Iterator<Item = &Uri> {
        self.imports.values().flat_map(|targets| targets.iter())
    }

    /// Every URI reachable from `roots`, including `roots` themselves.
    pub fn reachable_from<'a>(&self, roots: impl IntoIterator<Item = &'a Uri>) -> HashSet<Uri> {
        let mut stack: Vec<Uri> = roots.into_iter().cloned().collect();
        let mut reached = HashSet::new();
        while let Some(uri) = stack.pop() {
            if !reached.insert(uri.clone()) {
                continue;
            }
            stack.extend(self.imports_of(&uri).iter().cloned());
        }
        reached
    }

    /// Every URI that can reach one of `roots` through at least one import
    /// edge.
    ///
    /// This walks imports backwards: it returns documents that import a root,
    /// documents that import those documents, and so on. A root itself is
    /// included only when it is part of an import cycle or can reach another
    /// root.
    pub fn reachable_dependents_of<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Uri>,
    ) -> HashSet<Uri> {
        let roots: Vec<Uri> = roots.into_iter().cloned().collect();
        self.imports
            .keys()
            .filter(|source| {
                let targets = self.imports_of(source);
                roots
                    .iter()
                    .any(|root| targets.iter().any(|target| self.reaches(target, root)))
            })
            .cloned()
            .collect()
    }

    /// Every URI in the same weakly connected component as `roots`.
    ///
    /// Edges are followed in both directions, so this contains direct imports,
    /// importers, and dependencies of those importers. Roots themselves are
    /// always included. Dangling targets that have not been analyzed do not
    /// connect documents.
    pub fn weakly_connected_from<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Uri>,
    ) -> HashSet<Uri> {
        let mut incoming: HashMap<Uri, Vec<Uri>> = HashMap::new();
        for (source, targets) in &self.imports {
            for target in targets {
                if self.imports.contains_key(target) {
                    incoming
                        .entry(target.clone())
                        .or_default()
                        .push(source.clone());
                }
            }
        }

        let mut connected = HashSet::new();
        let mut stack: Vec<Uri> = roots.into_iter().cloned().collect();
        while let Some(uri) = stack.pop() {
            if !connected.insert(uri.clone()) {
                continue;
            }
            stack.extend(
                self.imports_of(&uri)
                    .iter()
                    .filter(|target| self.imports.contains_key(*target))
                    .cloned(),
            );
            if let Some(sources) = incoming.get(&uri) {
                stack.extend(sources.iter().cloned());
            }
        }
        connected
    }

    /// Whether there is a directed import chain from `source` to `target`.
    pub fn reaches(&self, source: &Uri, target: &Uri) -> bool {
        self.reachable_from([source]).contains(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(path: &str) -> Uri {
        format!("file://{path}").parse().expect("valid uri")
    }

    #[test]
    fn reachability_is_directional_and_transitive() {
        let main = uri("/tmp/main.zsh");
        let lib = uri("/tmp/lib.zsh");
        let shared = uri("/tmp/shared.zsh");
        let mut graph = ImportGraph::default();
        graph.set_imports(main.clone(), vec![lib.clone()]);
        graph.set_imports(lib.clone(), vec![shared.clone()]);

        assert_eq!(graph.imports_of(&main), [lib.clone()].as_slice());
        assert!(graph.reaches(&main, &lib));
        assert!(graph.reaches(&main, &shared));
        assert!(!graph.reaches(&lib, &main));
        assert_eq!(
            graph.reachable_from([&main]),
            HashSet::from([main.clone(), lib.clone(), shared.clone()])
        );
        assert_eq!(
            graph.reachable_dependents_of([&shared]),
            HashSet::from([main.clone(), lib.clone()])
        );
        assert_eq!(
            graph.reachable_dependents_of([&lib]),
            HashSet::from([main.clone()])
        );
        assert!(graph.reachable_dependents_of([&main]).is_empty());
    }

    #[test]
    fn branching_siblings_are_not_reachable_from_each_other() {
        let main = uri("/tmp/main.zsh");
        let left = uri("/tmp/left.zsh");
        let right = uri("/tmp/right.zsh");
        let mut graph = ImportGraph::default();
        graph.set_imports(main.clone(), vec![left.clone(), right.clone()]);
        graph.set_imports(left.clone(), vec![]);
        graph.set_imports(right.clone(), vec![]);

        assert!(!graph.reaches(&left, &right));
        assert!(!graph.reaches(&right, &left));
        assert_eq!(graph.reachable_from([&left]), HashSet::from([left.clone()]));
        assert_eq!(
            graph.reachable_dependents_of([&left]),
            HashSet::from([main.clone()])
        );
        assert_eq!(
            graph.weakly_connected_from([&left]),
            HashSet::from([main, left, right])
        );
    }

    #[test]
    fn cycles_are_traversed_once() {
        let a = uri("/tmp/a.zsh");
        let b = uri("/tmp/b.zsh");
        let mut graph = ImportGraph::default();
        graph.set_imports(a.clone(), vec![b.clone()]);
        graph.set_imports(b.clone(), vec![a.clone()]);

        assert!(graph.reaches(&a, &b));
        assert!(graph.reaches(&b, &a));
        assert_eq!(
            graph.reachable_dependents_of([&a]),
            HashSet::from([a.clone(), b.clone()])
        );
        assert_eq!(graph.reachable_from([&a]), HashSet::from([a, b]));
    }

    #[test]
    fn weak_components_include_dependencies_of_importers() {
        let a = uri("/tmp/a.zsh");
        let b = uri("/tmp/b.zsh");
        let c = uri("/tmp/c.zsh");
        let d = uri("/tmp/d.zsh");
        let e = uri("/tmp/e.zsh");
        let f = uri("/tmp/f.zsh");
        let mut graph = ImportGraph::default();
        graph.set_imports(a.clone(), vec![]);
        graph.set_imports(b.clone(), vec![a.clone(), c.clone()]);
        graph.set_imports(c.clone(), vec![d.clone()]);
        graph.set_imports(d.clone(), vec![]);
        graph.set_imports(e.clone(), vec![f.clone()]);
        graph.set_imports(f.clone(), vec![]);

        assert_eq!(
            graph.weakly_connected_from([&a]),
            HashSet::from([a, b, c, d])
        );
    }

    #[test]
    fn dangling_targets_do_not_connect_components() {
        let a = uri("/tmp/a.zsh");
        let b = uri("/tmp/b.zsh");
        let missing = uri("/tmp/missing.zsh");
        let mut graph = ImportGraph::default();
        graph.set_imports(a.clone(), vec![missing.clone()]);
        graph.set_imports(b.clone(), vec![missing]);

        assert_eq!(graph.weakly_connected_from([&a]), HashSet::from([a]));
    }

    #[test]
    fn removing_a_source_drops_its_outgoing_edges() {
        let source = uri("/tmp/source.zsh");
        let target = uri("/tmp/target.zsh");
        let mut graph = ImportGraph::default();
        graph.set_imports(source.clone(), vec![target]);

        graph.remove(&source);
        assert!(graph.imports_of(&source).is_empty());
    }
}
