//! Cross-document reference resolution, import scoping, and glob expansion.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};

use tower_lsp_server::ls_types::{Location, Position, Uri};

use super::common::{
    GlobImport, Import, ItemReferences, Namespace, ReferenceResults, UnresolvedReference,
    expand_braces, has_wildcard, literal_path, matches_component, normalize_path,
    self_directory_path,
};
use super::graph::ImportGraph;

/// One document's contribution to cross-document resolution.
#[derive(Debug, Clone)]
struct DocumentFacts {
    items: Vec<ItemReferences>,
    imports: Vec<Import>,
    glob_imports: Vec<GlobImport>,
    unresolved: Vec<UnresolvedReference>,
}

impl DocumentFacts {
    /// All resolved targets of this document's literal and glob imports.
    fn import_targets(&self) -> Vec<Uri> {
        let mut targets = Vec::new();
        let mut seen = HashSet::new();

        for import in &self.imports {
            for path in &import.paths {
                let Some(target) = resolve_import_uri(&import.uri, path) else {
                    continue;
                };
                if seen.insert(target.clone()) {
                    targets.push(target);
                }
            }
        }
        for glob_import in &self.glob_imports {
            for target in expand_glob_import(&glob_import.uri, &glob_import.glob) {
                if seen.insert(target.clone()) {
                    targets.push(target);
                }
            }
        }

        targets
    }
}

/// Resolves references across multiple files, with rules about what imports may
/// be followed.
///
/// Unresolved references are matched against items visible in the same import
/// chain. A match is attached only when the item is unique. Ambiguous,
/// unmatched, and dynamic-import cases stay unresolved.
#[derive(Debug, Default)]
pub struct GlobalReferenceResolver {
    documents: HashMap<Uri, DocumentFacts>,
    graph: ImportGraph,
    resolved: Vec<ItemReferences>,
}

impl GlobalReferenceResolver {
    /// Replaces `uri`'s contribution to the cross-document view and returns
    /// import targets that still need to be analyzed.
    pub fn update(&mut self, uri: &Uri, results: ReferenceResults<'_>) -> Vec<Uri> {
        let facts = DocumentFacts {
            items: results.items.to_vec(),
            imports: results.imports.to_vec(),
            glob_imports: results.glob_imports.to_vec(),
            unresolved: results.unresolved.to_vec(),
        };
        let targets = facts.import_targets();
        self.documents.insert(uri.clone(), facts);
        self.graph.set_imports(uri.clone(), targets);
        self.resolve();
        self.missing_imports()
    }

    /// Removes `uri`'s contribution from the cross-document view and returns
    /// import targets that still need to be analyzed.
    pub fn remove(&mut self, uri: &Uri) -> Vec<Uri> {
        self.graph.remove(uri);
        if self.documents.remove(uri).is_some() {
            self.resolve();
        }
        self.missing_imports()
    }

    /// Import targets of analyzed documents that have not been analyzed.
    fn missing_imports(&self) -> Vec<Uri> {
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for target in self.graph.targets() {
            if !self.documents.contains_key(target) && seen.insert(target.clone()) {
                missing.push(target.clone());
            }
        }
        missing.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        missing
    }

    /// The directed graph of direct imports between resolved documents.
    pub fn graph(&self) -> &ImportGraph {
        &self.graph
    }

    /// The reference locations for the item at `position` in `uri`.
    pub fn references_at(
        &self,
        uri: &Uri,
        position: Position,
        include_declaration: bool,
    ) -> Option<Vec<Location>> {
        let item = self
            .resolved
            .iter()
            .find(|item| item.contains_at(uri, position))?;
        Some(item.locations(include_declaration))
    }

    /// Rebuilds the merged items and unresolved matches for the current
    /// documents.
    fn resolve(&mut self) {
        let mut documents: Vec<(&Uri, &DocumentFacts)> = self.documents.iter().collect();
        documents.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

        let edges = resolved_edges(&documents, &self.graph);
        let visible = visible_scopes(&documents, &edges);

        let mut resolved = Vec::new();
        let mut indices: HashMap<(Namespace, String), Vec<usize>> = HashMap::new();
        for (_, facts) in &documents {
            for item in &facts.items {
                let index = resolved.len();
                resolved.push(item.clone());
                indices
                    .entry((item.namespace, item.name.clone()))
                    .or_default()
                    .push(index);
            }
        }

        for (uri, facts) in &documents {
            let Some(scope) = visible.get(*uri) else {
                continue;
            };
            for unresolved in &facts.unresolved {
                let key = (unresolved.namespace, unresolved.name.clone());
                let Some(candidates) = indices.get(&key) else {
                    continue;
                };
                let matches: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|index| scope.contains(&resolved[*index].declaration.uri))
                    .collect();
                if let [index] = matches.as_slice() {
                    resolved[*index].refs.push(unresolved.reference.clone());
                }
            }
        }

        self.resolved = resolved;
    }
}

/// The resolved imports whose targets are among the analyzed documents.
fn resolved_edges(
    documents: &[(&Uri, &DocumentFacts)],
    graph: &ImportGraph,
) -> HashMap<Uri, Vec<Uri>> {
    let known: HashSet<Uri> = documents.iter().map(|(uri, _)| (*uri).clone()).collect();
    let mut edges = HashMap::new();

    for (uri, _) in documents {
        let targets = graph
            .imports_of(uri)
            .iter()
            .filter(|target| known.contains(*target))
            .cloned()
            .collect();
        edges.insert((*uri).clone(), targets);
    }
    edges
}

/// The documents visible from each document within its import chain.
fn visible_scopes(
    documents: &[(&Uri, &DocumentFacts)],
    edges: &HashMap<Uri, Vec<Uri>>,
) -> HashMap<Uri, HashSet<Uri>> {
    let uris: Vec<Uri> = documents.iter().map(|(uri, _)| (*uri).clone()).collect();
    let mut incoming = HashSet::new();
    for (uri, targets) in edges {
        for target in targets {
            if target != uri {
                incoming.insert(target.clone());
            }
        }
    }

    let roots: Vec<Uri> = uris
        .iter()
        .filter(|uri| !incoming.contains(*uri))
        .cloned()
        .collect();
    let mut visible = HashMap::new();
    let mut covered = HashSet::new();

    for root in &roots {
        add_scope(root, edges, &mut visible, &mut covered);
    }
    for uri in &uris {
        if !covered.contains(uri) {
            add_scope(uri, edges, &mut visible, &mut covered);
        }
    }
    visible
}

/// Adds the forward import closure of `root` to every document it contains.
fn add_scope(
    root: &Uri,
    edges: &HashMap<Uri, Vec<Uri>>,
    visible: &mut HashMap<Uri, HashSet<Uri>>,
    covered: &mut HashSet<Uri>,
) {
    let mut stack = vec![root.clone()];
    let mut closure = HashSet::new();
    while let Some(uri) = stack.pop() {
        if !closure.insert(uri.clone()) {
            continue;
        }
        if let Some(targets) = edges.get(&uri) {
            stack.extend(targets.iter().cloned());
        }
    }

    for document in &closure {
        visible
            .entry(document.clone())
            .or_default()
            .extend(closure.iter().cloned());
        covered.insert(document.clone());
    }
}

/// Resolves an import operand against its containing document.
///
/// Supports literal paths and self-directory expressions of the form
/// `${0:A:h}` (with `:h` repeatable).
pub(super) fn resolve_import_uri(source: &Uri, raw: &str) -> Option<Uri> {
    let path = self_directory_path(source, raw).or_else(|| literal_path(raw))?;
    let absolute = if path.is_absolute() {
        path
    } else {
        source.to_file_path()?.parent()?.join(path)
    };
    Uri::from_file_path(normalize_path(&absolute))
}

/// Expands a static glob import against its containing document's directory.
fn expand_glob_import(source: &Uri, glob: &str) -> Vec<Uri> {
    let Some(pattern) = glob_path(source, glob) else {
        return Vec::new();
    };
    let pattern = normalize_path(&pattern);
    let pattern = pattern.to_string_lossy();

    let mut paths = Vec::new();
    for expanded in expand_braces(&pattern) {
        let (root, components) = split_pattern(&expanded);
        collect_glob_matches(&root, &components, &mut paths);
    }
    paths.sort();
    paths.dedup();
    paths.into_iter().filter_map(Uri::from_file_path).collect()
}

/// Resolves the static part of a glob pattern to an absolute path.
fn glob_path(source: &Uri, glob: &str) -> Option<PathBuf> {
    if glob.is_empty() {
        return None;
    }

    let path = if glob == "~" || glob.starts_with("~/") {
        let home = env::var_os("HOME").map(PathBuf::from)?;
        if glob == "~" {
            home
        } else {
            home.join(&glob[2..])
        }
    } else if glob.starts_with('~') {
        return None;
    } else {
        PathBuf::from(glob)
    };

    if path.is_absolute() {
        Some(path)
    } else {
        let document = source.to_file_path()?;
        Some(document.parent()?.join(path))
    }
}

/// Splits a normalized pattern into its root and path components.
fn split_pattern(pattern: &str) -> (PathBuf, Vec<String>) {
    let root = if pattern.starts_with('/') {
        PathBuf::from("/")
    } else {
        PathBuf::from(".")
    };
    let components = pattern
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .map(ToOwned::to_owned)
        .collect();
    (root, components)
}

/// Collects regular files matching the remaining pattern components.
fn collect_glob_matches(directory: &Path, components: &[String], out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = components.split_first() else {
        return;
    };

    if first == "**" {
        collect_double_star_matches(directory, components, out);
    } else if has_wildcard(first) {
        collect_wildcard_matches(directory, first, rest, out);
    } else {
        collect_literal_match(directory, first, rest, out);
    }
}

/// Collects matches for a leading `**` pattern component.
fn collect_double_star_matches(directory: &Path, components: &[String], out: &mut Vec<PathBuf>) {
    let rest = &components[1..];
    if rest.is_empty() {
        collect_regular_files(directory, out);
        return;
    }

    collect_glob_matches(directory, rest, out);
    for entry in sorted_entries(directory) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            collect_glob_matches(&entry.path(), components, out);
        }
    }
}

/// Collects matches for one wildcard component followed by `rest`.
fn collect_wildcard_matches(
    directory: &Path,
    pattern: &str,
    rest: &[String],
    out: &mut Vec<PathBuf>,
) {
    for entry in sorted_entries(directory) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !matches_component(pattern, &name) {
            continue;
        }
        let path = entry.path();
        if rest.is_empty() {
            if path.is_file() {
                out.push(path);
            }
        } else if path.is_dir() {
            collect_glob_matches(&path, rest, out);
        }
    }
}

/// Collects the match for one literal component followed by `rest`.
fn collect_literal_match(
    directory: &Path,
    component: &str,
    rest: &[String],
    out: &mut Vec<PathBuf>,
) {
    let next = directory.join(component);
    if rest.is_empty() {
        if next.is_file() {
            out.push(next);
        }
    } else if next.is_dir() {
        collect_glob_matches(&next, rest, out);
    }
}

/// Lists one directory's entries sorted by name.
fn sorted_entries(directory: &Path) -> Vec<std::fs::DirEntry> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    entries
}

/// Collects all regular files under `directory` without following symlinked
/// directories.
fn collect_regular_files(directory: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                collect_regular_files(&entry.path(), out);
            }
        } else if file_type.is_file() {
            out.push(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tower_lsp_server::ls_types::{Location, Position, Uri};
    use tree_sitter::{Parser, Tree};

    use super::super::common::{Extent, self_directory_path};
    use super::resolve_import_uri;
    use super::*;
    use crate::analysis::{Analyzer, DocumentContext};
    use crate::references::GlobalReferenceAnalyzer;

    fn parse(text: &str) -> Tree {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_zsh::LANGUAGE.into())
            .expect("zsh grammar is valid");
        parser.parse(text, None).expect("tree is produced")
    }

    fn uri(path: &str) -> Uri {
        format!("file://{path}").parse().expect("valid uri")
    }

    /// The analyzer after walking and finishing `text` at `path`, parsed on its
    /// own.
    fn analyzer_at(path: &str, text: &str) -> GlobalReferenceAnalyzer {
        let tree = parse(text);
        let uri = uri(path);
        let context = DocumentContext::new(&uri, text);
        let mut analyzer = GlobalReferenceAnalyzer::default();
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [&mut analyzer]);
        analyzer.finish(&uri);
        analyzer
    }

    /// The analyzer after walking and finishing `text`, parsed on its own.
    fn analyzer_of(text: &str) -> GlobalReferenceAnalyzer {
        analyzer_at("/tmp/a.zsh", text)
    }

    fn temp_root(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("zsh-ls-{label}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root is created");
        root
    }

    fn extent(start: (u32, u32), end: (u32, u32)) -> Extent {
        Extent {
            start: Position {
                line: start.0,
                character: start.1,
            },
            end: Position {
                line: end.0,
                character: end.1,
            },
        }
    }

    #[test]
    fn resolver_follows_folded_variable_imports() {
        let main = analyzer_of("ZSH=/opt/zsh\nsource $ZSH/lib.zsh\n");
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&uri("/tmp/main.zsh"), main.results()),
            [uri("/opt/zsh/lib.zsh")]
        );
    }

    #[test]
    fn resolver_follows_only_literal_imports() {
        let text = concat!(
            "source ./lib.zsh\n",
            ". /etc/zsh/zshrc\n",
            "source \"$ZDOTDIR/x.zsh\"\n",
            "source \"$ZDOTDIR/*.zsh\"\n",
            "source ./sub/../lib2.zsh\n",
            "source 'literal path.zsh'\n",
        );
        let main = analyzer_at("/tmp/main.zsh", text);
        let mut resolver = GlobalReferenceResolver::default();

        let followups = resolver.update(&uri("/tmp/main.zsh"), main.results());
        assert_eq!(
            followups,
            [
                uri("/etc/zsh/zshrc"),
                uri("/tmp/lib.zsh"),
                uri("/tmp/lib2.zsh"),
                Uri::from_file_path("/tmp/literal path.zsh").expect("valid path"),
            ]
        );
    }

    #[test]
    fn resolver_expands_glob_imports() {
        let root = temp_root("glob-imports");
        let lib = root.join("lib");
        let nested = lib.join("sub");
        std::fs::create_dir_all(&nested).expect("glob directories are created");
        std::fs::create_dir_all(lib.join("ignored.zsh")).expect("directory is created");
        let paths = [lib.join("a.zsh"), lib.join("b.zsh"), nested.join("c.zsh")];
        for path in &paths {
            std::fs::write(path, "").expect("glob file is written");
        }

        let main_path = root.join("main.zsh");
        let main = analyzer_at(
            main_path.to_str().expect("temp path is utf-8"),
            concat!(
                "source ./lib/*.zsh\n",
                "source ./lib/**/*(N-.)\n",
                "source ./lib/{a,b}.zsh\n",
            ),
        );
        let main_uri = uri(main_path.to_str().expect("temp path is utf-8"));
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&main_uri, main.results()),
            paths.map(|path| Uri::from_file_path(path).expect("valid file uri"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_import_resolves_cross_file_references() {
        let root = temp_root("glob-references");
        let lib = root.join("lib");
        std::fs::create_dir_all(&lib).expect("lib directory is created");
        let lib_path = lib.join("helpers.zsh");
        std::fs::write(&lib_path, "from_glob() { :; }\n").expect("lib file is written");

        let main_path = root.join("main.zsh");
        let main = analyzer_at(
            main_path.to_str().expect("temp path is utf-8"),
            "source ./lib/*.zsh\nfrom_glob\n",
        );
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let main_uri = uri(main_path.to_str().expect("temp path is utf-8"));
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&main_uri, main.results()),
            [lib_uri.clone()]
        );
        let lib = analyzer_at(
            lib_path.to_str().expect("temp path is utf-8"),
            "from_glob() { :; }\n",
        );
        assert!(resolver.update(&lib_uri, lib.results()).is_empty());

        let references = resolver
            .references_at(
                &main_uri,
                Position {
                    line: 1,
                    character: 1,
                },
                true,
            )
            .expect("glob-imported declaration is found");
        assert_eq!(references.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolver_resolves_self_directory_imports() {
        let main = analyzer_at(
            "/tmp/scripts/main.zsh",
            concat!(
                "source ${0:A:h}/lib.zsh\n",
                "source \"${0:A:h:h}/shared/lib.zsh\"\n",
            ),
        );
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&uri("/tmp/scripts/main.zsh"), main.results()),
            [uri("/tmp/scripts/lib.zsh"), uri("/tmp/shared/lib.zsh")]
        );
    }

    #[test]
    fn self_directory_requires_canonicalising_modifier() {
        let source = uri("/tmp/scripts/main.zsh");
        for raw in [
            "${0:h}/lib.zsh",
            "${0:A}/lib.zsh",
            "${0:a:h}/lib.zsh",
            "${0:A:h}/$name.zsh",
            "${0:A:h}x.zsh",
            "${0:A:h:x}/lib.zsh",
            "\"${0:A:h}/$name.zsh\"",
        ] {
            assert_eq!(resolve_import_uri(&source, raw), None, "{raw}");
        }

        assert_eq!(
            resolve_import_uri(&source, "${0:A:h}/lib.zsh"),
            Some(uri("/tmp/scripts/lib.zsh"))
        );
        assert_eq!(
            resolve_import_uri(&source, "\"${0:A:h}/lib.zsh\""),
            Some(uri("/tmp/scripts/lib.zsh"))
        );
    }

    #[test]
    fn single_quoted_self_directory_is_literal() {
        let source = uri("/tmp/scripts/main.zsh");
        assert!(self_directory_path(&source, "'${0:A:h}/lib.zsh'").is_none());
        assert_eq!(
            resolve_import_uri(&source, "'${0:A:h}/lib.zsh'"),
            Some(
                Uri::from_file_path("/tmp/scripts/${0:A:h}/lib.zsh").expect("valid literal target")
            )
        );
    }

    #[test]
    fn resolver_follows_self_directory_imports() {
        let main = analyzer_at("/tmp/scripts/main.zsh", "source ${0:A:h}/lib.zsh\ngreet\n");
        let lib = analyzer_at("/tmp/scripts/lib.zsh", "greet() { :; }\n");
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&uri("/tmp/scripts/main.zsh"), main.results()),
            [uri("/tmp/scripts/lib.zsh")]
        );
        assert!(
            resolver
                .update(&uri("/tmp/scripts/lib.zsh"), lib.results())
                .is_empty()
        );

        let references = resolver
            .references_at(
                &uri("/tmp/scripts/main.zsh"),
                Position {
                    line: 1,
                    character: 1,
                },
                true,
            )
            .expect("self-directory import resolves");
        assert_eq!(references.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn self_directory_canonicalizes_symlinked_documents() {
        use std::os::unix::fs::symlink;
        use std::time::{SystemTime, UNIX_EPOCH};

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "zsh-ls-self-directory-test-{}-{stamp}",
            std::process::id()
        ));
        let real_dir = root.join("real");
        let link_dir = root.join("link");
        std::fs::create_dir_all(&real_dir).expect("real directory is created");
        std::fs::create_dir_all(&link_dir).expect("link directory is created");
        let real_script = real_dir.join("main.zsh");
        let link_script = link_dir.join("main.zsh");
        std::fs::write(&real_script, "").expect("script is written");
        symlink(&real_script, &link_script).expect("symlink is created");

        let source = Uri::from_file_path(&link_script).expect("valid symlink uri");
        let actual = resolve_import_uri(&source, "${0:A:h}/lib.zsh");
        let real_dir = std::fs::canonicalize(&real_dir).expect("real directory is canonical");
        let expected = Uri::from_file_path(real_dir.join("lib.zsh")).expect("valid target uri");

        assert_eq!(actual, Some(expected));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolver_expands_tilde_imports() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return;
        };
        let main = analyzer_at("/tmp/main.zsh", "source ~/.zshrc\n");
        let mut resolver = GlobalReferenceResolver::default();

        let followups = resolver.update(&uri("/tmp/main.zsh"), main.results());
        assert_eq!(
            followups,
            [Uri::from_file_path(home.join(".zshrc")).expect("valid path")]
        );
    }

    #[test]
    fn resolver_attaches_cross_file_references() {
        let main = analyzer_at("/tmp/main.zsh", "source ./lib.zsh\ngreet\n");
        let lib = analyzer_at("/tmp/lib.zsh", "greet() {\n  echo hi\n}\n");
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&uri("/tmp/main.zsh"), main.results()),
            [uri("/tmp/lib.zsh")]
        );
        assert!(
            resolver
                .update(&uri("/tmp/lib.zsh"), lib.results())
                .is_empty()
        );

        let from_ref = resolver
            .references_at(
                &uri("/tmp/main.zsh"),
                Position {
                    line: 1,
                    character: 1,
                },
                false,
            )
            .expect("reference resolves to declaration");
        assert_eq!(
            from_ref,
            [Location {
                uri: uri("/tmp/main.zsh"),
                range: extent((1, 0), (1, 5)).into(),
            }]
        );

        let from_declaration = resolver
            .references_at(
                &uri("/tmp/lib.zsh"),
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("declaration finds cross-file reference");
        assert_eq!(
            from_declaration,
            [
                Location {
                    uri: uri("/tmp/lib.zsh"),
                    range: extent((0, 0), (0, 5)).into(),
                },
                Location {
                    uri: uri("/tmp/main.zsh"),
                    range: extent((1, 0), (1, 5)).into(),
                },
            ]
        );
    }

    #[test]
    fn resolver_leaves_ambiguous_references_unresolved() {
        let main = analyzer_at("/tmp/main.zsh", "source ./a.zsh\nsource ./b.zsh\nshared\n");
        let a = analyzer_at("/tmp/a.zsh", "shared() { :; }\n");
        let b = analyzer_at("/tmp/b.zsh", "shared() { :; }\n");
        let mut resolver = GlobalReferenceResolver::default();

        resolver.update(&uri("/tmp/main.zsh"), main.results());
        resolver.update(&uri("/tmp/a.zsh"), a.results());
        resolver.update(&uri("/tmp/b.zsh"), b.results());

        assert!(
            resolver
                .references_at(
                    &uri("/tmp/main.zsh"),
                    Position {
                        line: 2,
                        character: 1,
                    },
                    false,
                )
                .is_none()
        );

        let from_a = resolver
            .references_at(
                &uri("/tmp/a.zsh"),
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("declaration is visible");
        assert_eq!(from_a.len(), 1);
    }

    #[test]
    fn resolver_handles_import_cycles() {
        let a = analyzer_at("/tmp/a.zsh", "source ./b.zsh\nfrom_a() { :; }\nfrom_b\n");
        let b = analyzer_at("/tmp/b.zsh", "source ./a.zsh\nfrom_b() { :; }\nfrom_a\n");
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&uri("/tmp/a.zsh"), a.results()),
            [uri("/tmp/b.zsh")]
        );
        assert!(resolver.update(&uri("/tmp/b.zsh"), b.results()).is_empty());

        let from_a = resolver
            .references_at(
                &uri("/tmp/a.zsh"),
                Position {
                    line: 1,
                    character: 1,
                },
                true,
            )
            .expect("cycle resolves across both documents");
        assert_eq!(from_a.len(), 2);
        assert_eq!(from_a[0].uri, uri("/tmp/a.zsh"));
        assert_eq!(from_a[1].uri, uri("/tmp/b.zsh"));
    }

    #[test]
    fn resolver_reports_global_missing_imports() {
        let main = analyzer_of("source ./lib.zsh\n");
        let other = analyzer_of("other() { :; }\n");
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&uri("/tmp/main.zsh"), main.results()),
            [uri("/tmp/lib.zsh")]
        );
        assert_eq!(
            resolver.update(&uri("/tmp/other.zsh"), other.results()),
            [uri("/tmp/lib.zsh")]
        );
    }

    #[test]
    fn resolver_remove_reports_still_missing_imports() {
        let main = analyzer_of("source ./lib.zsh\n");
        let lib = analyzer_of("from_lib() { :; }\n");
        let mut resolver = GlobalReferenceResolver::default();

        resolver.update(&uri("/tmp/main.zsh"), main.results());
        assert!(
            resolver
                .update(&uri("/tmp/lib.zsh"), lib.results())
                .is_empty()
        );
        assert_eq!(resolver.remove(&uri("/tmp/lib.zsh")), [uri("/tmp/lib.zsh")]);
        assert!(resolver.remove(&uri("/tmp/main.zsh")).is_empty());
    }

    #[test]
    fn resolver_maintains_a_directed_import_graph() {
        let main_uri = uri("/tmp/main.zsh");
        let lib_uri = uri("/tmp/lib.zsh");
        let main = analyzer_of("source ./lib.zsh\n");
        let lib = analyzer_of("from_lib() { :; }\n");
        let mut resolver = GlobalReferenceResolver::default();

        assert_eq!(
            resolver.update(&main_uri, main.results()),
            [lib_uri.clone()]
        );
        assert!(resolver.update(&lib_uri, lib.results()).is_empty());

        let graph = resolver.graph();
        assert_eq!(graph.imports_of(&main_uri), [lib_uri.clone()].as_slice());
        assert!(graph.imports_of(&lib_uri).is_empty());
        assert!(graph.reaches(&main_uri, &lib_uri));
        assert!(!graph.reaches(&lib_uri, &main_uri));

        let updated = analyzer_of("true\n");
        resolver.update(&main_uri, updated.results());
        assert!(resolver.graph().imports_of(&main_uri).is_empty());

        resolver.remove(&lib_uri);
        assert!(resolver.graph().imports_of(&lib_uri).is_empty());
    }
}
