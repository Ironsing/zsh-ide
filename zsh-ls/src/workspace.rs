//! Owns the server's documents and analyses, and drives analysis closure.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use tower_lsp_server::ls_types::{
    Diagnostic, DidChangeTextDocumentParams, DocumentHighlight, DocumentSymbol, FileChangeType,
    FileEvent, FoldingRange, Location, Position, TextDocumentItem, Uri, WorkspaceEdit,
};

use crate::analysis::AnalysisStore;
use crate::documents::{DocumentStore, SyncError};

/// Zsh-ish extensions recognized under workspace roots.
pub(crate) const ZSH_ISH_EXTENSIONS: &[&str] = &["zsh", "zsh-theme"];

/// Zsh-ish dotfile names recognized under workspace roots.
pub(crate) const ZSH_ISH_FILENAMES: &[&str] = &[
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    ".zlogout",
    ".zpreztorc",
];

/// Whether `path` is a zsh-ish file.
fn is_zsh_ish_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    ZSH_ISH_FILENAMES.contains(&name)
        || ZSH_ISH_EXTENSIONS
            .iter()
            .any(|extension| path.extension().and_then(|ext| ext.to_str()) == Some(*extension))
}

/// Collects zsh-ish regular files below `directory`.
fn collect_zsh_ish_files(directory: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_zsh_ish_files(&entry.path(), out);
        } else if file_type.is_file() && is_zsh_ish_file(&entry.path()) {
            out.push(entry.path());
        }
    }
}

/// Collects zsh-ish file URIs under `roots`, sorted and deduplicated.
fn zsh_ish_uris_in_roots(roots: &[Uri]) -> Vec<Uri> {
    let mut paths = Vec::new();
    for root in roots {
        let Some(root_path) = root.to_file_path() else {
            continue;
        };
        collect_zsh_ish_files(root_path.as_ref(), &mut paths);
    }
    paths.sort();
    paths.dedup();
    paths.into_iter().filter_map(Uri::from_file_path).collect()
}

/// The documents and analyses known to the server.
#[derive(Debug, Default)]
pub struct Workspace {
    documents: DocumentStore,
    analyses: AnalysisStore,
    workspace_roots: Vec<Uri>,
}

impl Workspace {
    /// Sets the workspace roots used for workspace scans.
    pub fn set_workspace_roots(&mut self, roots: Vec<Uri>) {
        self.workspace_roots = roots;
    }

    /// The workspace roots used for workspace scans.
    pub fn workspace_roots(&self) -> &[Uri] {
        &self.workspace_roots
    }

    /// Applies workspace-root membership changes and unloads dependencies
    /// under removed roots.
    ///
    /// Returns the roots that were not already present before the update.
    pub fn update_workspace_folders(
        &mut self,
        added: impl IntoIterator<Item = Uri>,
        removed: impl IntoIterator<Item = Uri>,
    ) -> Vec<Uri> {
        let added: Vec<Uri> = added.into_iter().collect();
        let removed: Vec<Uri> = removed.into_iter().collect();

        let effective_added = self.apply_workspace_root_changes(&added, &removed);
        let missing = self.unload_removed_dependencies(&removed);
        self.analyze_missing_imports(missing);
        self.prune_unreachable_dependencies();
        effective_added
    }

    /// Scans all current workspace roots.
    pub fn scan_workspace_roots(&mut self) {
        let roots = self.workspace_roots.clone();
        self.scan_workspace_roots_for(&roots);
    }

    /// Scans the supplied workspace roots without rescanning other roots.
    pub fn scan_workspace_roots_for(&mut self, roots: &[Uri]) {
        let mut missing = Vec::new();
        let to_analyze = self.load_candidates_for_analysis(zsh_ish_uris_in_roots(roots));
        missing.extend(self.analyze_documents(to_analyze));
        self.analyze_missing_imports(missing);
        self.prune_unreachable_dependencies();
    }

    /// Updates the root list for added and removed workspace folders, returning
    /// only the roots that were newly added.
    fn apply_workspace_root_changes(&mut self, added: &[Uri], removed: &[Uri]) -> Vec<Uri> {
        self.workspace_roots.retain(|root| !removed.contains(root));
        let mut effective_added = Vec::new();
        for root in added {
            if !self.workspace_roots.contains(root) {
                self.workspace_roots.push(root.clone());
                effective_added.push(root.clone());
            }
        }
        effective_added
    }

    /// Unloads dependencies under removed roots that no workspace still covers.
    fn unload_removed_dependencies(&mut self, removed: &[Uri]) -> Vec<Uri> {
        let removed_paths: Vec<PathBuf> = removed
            .iter()
            .filter_map(|root| root.to_file_path().map(|path| path.into_owned()))
            .collect();
        let targets: Vec<Uri> = self
            .documents
            .dependency_uris()
            .into_iter()
            .filter(|uri| {
                let Some(path) = uri.to_file_path() else {
                    return false;
                };
                let path = path.as_ref();
                removed_paths.iter().any(|root| path.starts_with(root))
                    && !self.path_is_in_workspace(path)
            })
            .collect();

        let mut missing = Vec::new();
        for uri in targets {
            if self.documents.unload(&uri).is_some() {
                missing.extend(self.analyses.close(&uri));
            }
        }
        missing
    }

    /// Loads missing candidates from disk and returns those ready for analysis.
    ///
    /// Existing client documents are kept as-is but promoted to dependency
    /// provenance so closing them can reload their workspace-backed contents.
    fn load_candidates_for_analysis(
        &mut self,
        candidates: impl IntoIterator<Item = Uri>,
    ) -> Vec<Uri> {
        let mut loaded = Vec::new();
        for candidate in candidates {
            self.documents.load(&candidate);
            if self.documents.get(&candidate).is_some() {
                loaded.push(candidate);
            }
        }
        loaded
    }

    /// Opens a document, marks it as workspace-backed when applicable, and
    /// analyzes its transitive import closure.
    pub fn open(&mut self, item: TextDocumentItem) {
        let uri = item.uri.clone();
        let root_backed = uri.to_file_path().is_some_and(|path| {
            is_zsh_ish_file(path.as_ref()) && self.path_is_in_workspace(path.as_ref())
        });
        self.documents.open(item);
        if root_backed {
            self.documents.load(&uri);
        }

        let missing = self.analyze_documents([uri]);
        self.analyze_missing_imports(missing);
        self.prune_unreachable_dependencies();
    }

    /// Reacts to watched-file events for zsh-ish files under workspace roots.
    ///
    /// Events are processed even when no client document is open so workspace
    /// diagnostics stay current. Deleting a client-open document keeps its
    /// contents and drops only its dependency provenance.
    pub fn watched_files_changed(&mut self, changes: impl IntoIterator<Item = FileEvent>) {
        let mut to_analyze = Vec::new();
        let mut missing = Vec::new();
        for event in changes {
            let Some(path) = event.uri.to_file_path() else {
                continue;
            };
            if !is_zsh_ish_file(path.as_ref()) || !self.path_is_in_workspace(path.as_ref()) {
                continue;
            }
            self.apply_watched_file_event(event, &mut to_analyze, &mut missing);
        }

        missing.extend(self.analyze_documents(to_analyze));
        self.analyze_missing_imports(missing);
        self.prune_unreachable_dependencies();
    }

    /// Applies one created, changed, or deleted-file event to the document store.
    fn apply_watched_file_event(
        &mut self,
        event: FileEvent,
        to_analyze: &mut Vec<Uri>,
        missing: &mut Vec<Uri>,
    ) {
        let FileEvent { uri, typ } = event;
        if typ == FileChangeType::CREATED {
            self.documents.load(&uri);
            if self.documents.get(&uri).is_some() {
                to_analyze.push(uri);
            }
        } else if typ == FileChangeType::CHANGED {
            if self.documents.is_client_open(&uri) {
                return;
            }
            if self.documents.get(&uri).is_none() {
                if self.documents.load(&uri).is_some() {
                    to_analyze.push(uri);
                }
            } else if self.documents.reload(&uri) {
                to_analyze.push(uri);
            } else {
                missing.extend(self.remove_document(&uri));
            }
        } else if typ == FileChangeType::DELETED {
            missing.extend(self.delete_document(&uri));
        }
    }

    /// Whether `path` lies under one of the workspace roots.
    fn path_is_in_workspace(&self, path: &Path) -> bool {
        self.workspace_roots.iter().any(|root| {
            root.to_file_path()
                .is_some_and(|root_path| path.starts_with(root_path.as_ref()))
        })
    }

    /// Handles a watched-file deletion.
    ///
    /// Client-open documents keep their contents and lose only their dependency
    /// provenance (`Both` becomes `Client`, `Client` is unchanged). A
    /// dependency-only document is removed along with its analysis.
    fn delete_document(&mut self, uri: &Uri) -> Vec<Uri> {
        if self.documents.is_client_open(uri) {
            self.documents.unload(uri);
            Vec::new()
        } else {
            self.remove_document(uri)
        }
    }

    /// Removes a document from the document store and its analysis.
    ///
    /// Returns import targets that still need analysis, or an empty vector if
    /// no document was loaded for `uri`.
    fn remove_document(&mut self, uri: &Uri) -> Vec<Uri> {
        if self.documents.close(uri).is_some() || self.documents.unload(uri).is_some() {
            self.analyses.close(uri)
        } else {
            Vec::new()
        }
    }

    /// Applies a document change and re-analyzes its import closure.
    pub fn change(&mut self, params: DidChangeTextDocumentParams) -> Result<(), SyncError> {
        let uri = params.text_document.uri.clone();
        self.documents.change(params)?;
        let missing = self.analyze_documents([uri]);
        self.analyze_missing_imports(missing);
        self.prune_unreachable_dependencies();
        Ok(())
    }

    /// Closes a client document and refreshes the remaining documents.
    ///
    /// A closed `Both` document is reloaded from disk as a dependency by the
    /// document store and must be re-analyzed explicitly, since it may not be
    /// imported by any other document and therefore may not appear in the
    /// missing-import list. A dependency-only document is left loaded.
    pub fn close(&mut self, uri: &Uri) {
        if self.documents.close(uri).is_some() {
            let reloaded_as_dependency = self.documents.dependency_uris().contains(uri);
            let mut missing = self.analyses.close(uri);
            if reloaded_as_dependency {
                missing.extend(self.analyze_documents([uri.clone()]));
            }
            self.analyze_missing_imports(missing);
            self.prune_unreachable_dependencies();
        }
    }

    /// Analyzes existing documents and returns the imports they are missing.
    fn analyze_documents(&mut self, uris: impl IntoIterator<Item = Uri>) -> Vec<Uri> {
        let mut missing = Vec::new();
        for uri in uris {
            let Workspace {
                documents,
                analyses,
                ..
            } = self;
            let Some(document) = documents.get(&uri) else {
                continue;
            };
            missing.extend(analyses.analyze(&uri, &document.tree, &document.text));
        }
        missing
    }

    /// Loads and analyzes `missing` imports and their transitive imports.
    fn analyze_missing_imports(&mut self, missing: impl IntoIterator<Item = Uri>) {
        let mut queue: VecDeque<Uri> = missing.into_iter().collect();
        let mut attempted: HashSet<Uri> = HashSet::new();

        while let Some(uri) = queue.pop_front() {
            if !attempted.insert(uri.clone()) || self.analyses.is_analyzed(&uri) {
                continue;
            }
            let Workspace {
                documents,
                analyses,
                ..
            } = self;
            let Some(document) = documents.load(&uri) else {
                continue;
            };
            queue.extend(analyses.analyze(&uri, &document.tree, &document.text));
        }
    }

    /// Removes dependency provenance for documents outside the weakly connected
    /// import component containing an open document and outside workspace
    /// roots, and discards analyses of unloaded dependencies.
    fn prune_unreachable_dependencies(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        let open = self.documents.client_uris();
        let open_set: HashSet<Uri> = open.iter().cloned().collect();
        let graph = self.analyses.import_graph();
        let needed = graph.weakly_connected_from(&open);
        let dependencies = self.documents.dependency_uris();
        let stale: Vec<Uri> = dependencies
            .into_iter()
            .filter(|uri| {
                let in_workspace = uri
                    .to_file_path()
                    .is_some_and(|path| self.path_is_in_workspace(path.as_ref()));
                if in_workspace {
                    return false;
                }
                !needed.contains(uri)
                    || (open_set.contains(uri) && graph.reachable_dependents_of([uri]).is_empty())
            })
            .collect();

        for uri in stale {
            if self.documents.unload(&uri).is_some() {
                self.analyses.close(&uri);
            }
        }
    }

    /// The folding ranges found for `uri`.
    pub fn folding_ranges(&self, uri: &Uri) -> Option<Vec<FoldingRange>> {
        self.analyses
            .folding_ranges(uri)
            .map(|ranges| ranges.to_vec())
    }

    /// The symbols found for `uri`.
    pub fn symbols(&self, uri: &Uri) -> Option<Vec<DocumentSymbol>> {
        self.analyses.symbols(uri).map(|symbols| symbols.to_vec())
    }

    /// The URIs of all currently loaded documents, sorted by URI.
    pub fn uris(&self) -> Vec<Uri> {
        self.documents.uris()
    }

    /// The diagnostics found for `uri`.
    pub fn diagnostics(&self, uri: &Uri) -> Option<Vec<Diagnostic>> {
        self.analyses.diagnostics(uri)
    }

    /// The reference locations for the item at `position` in `uri`.
    pub fn references(
        &self,
        uri: &Uri,
        position: Position,
        include_declaration: bool,
    ) -> Option<Vec<Location>> {
        self.analyses
            .references_at(uri, position, include_declaration)
    }

    /// A workspace edit renaming the item at `position` in `uri` to `new_name`.
    pub fn rename(&self, uri: &Uri, position: Position, new_name: &str) -> Option<WorkspaceEdit> {
        self.analyses.rename_at(uri, position, new_name)
    }

    /// The declaration location for the item at `position` in `uri`.
    pub fn definition(&self, uri: &Uri, position: Position) -> Option<Location> {
        self.analyses.definition_at(uri, position)
    }

    /// The document highlights for the item at `position` in `uri`.
    pub fn document_highlights(
        &self,
        uri: &Uri,
        position: Position,
    ) -> Option<Vec<DocumentHighlight>> {
        self.analyses.document_highlights(uri, position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::{
        TextDocumentContentChangeEvent, VersionedTextDocumentIdentifier,
    };

    fn uri(path: &str) -> Uri {
        format!("file://{path}").parse().expect("valid uri")
    }

    fn open_item(path: &str, text: &str) -> TextDocumentItem {
        TextDocumentItem {
            uri: uri(path),
            language_id: "zsh".to_string(),
            version: 1,
            text: text.to_string(),
        }
    }

    fn change_params(path: &str, version: i32, text: &str) -> DidChangeTextDocumentParams {
        DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri(path),
                version,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_string(),
            }],
        }
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zsh-ls-workspace-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp directory is created");
        dir
    }

    fn open_file(path: &std::path::Path, text: &str) -> TextDocumentItem {
        TextDocumentItem {
            uri: Uri::from_file_path(path).expect("valid file uri"),
            language_id: "zsh".to_string(),
            version: 1,
            text: text.to_string(),
        }
    }

    #[test]
    fn open_analyzes_the_document() {
        let mut workspace = Workspace::default();
        workspace.open(open_item("/tmp/a.zsh", "FIRST=1\n"));

        let symbols = workspace
            .symbols(&uri("/tmp/a.zsh"))
            .expect("symbols exist");
        assert_eq!(symbols[0].name, "FIRST");
    }

    #[test]
    fn change_reanalyzes_the_document() {
        let mut workspace = Workspace::default();
        workspace.open(open_item("/tmp/a.zsh", "FIRST=1\n"));
        workspace
            .change(change_params("/tmp/a.zsh", 2, "SECOND=2\n"))
            .expect("change applies");

        let symbols = workspace
            .symbols(&uri("/tmp/a.zsh"))
            .expect("symbols exist");
        assert_eq!(symbols[0].name, "SECOND");
    }

    #[test]
    fn open_records_diagnostics() {
        let mut workspace = Workspace::default();
        workspace.open(open_item("/tmp/a.zsh", "echo )\n"));

        let diagnostics = workspace
            .diagnostics(&uri("/tmp/a.zsh"))
            .expect("diagnostics recorded");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "unexpected `)`");
    }

    #[test]
    fn change_refreshes_diagnostics() {
        let mut workspace = Workspace::default();
        workspace.open(open_item("/tmp/a.zsh", "echo )\n"));
        workspace
            .change(change_params("/tmp/a.zsh", 2, "echo hi\n"))
            .expect("change applies");

        let diagnostics = workspace
            .diagnostics(&uri("/tmp/a.zsh"))
            .expect("diagnostics recorded");
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn close_removes_the_document() {
        let mut workspace = Workspace::default();
        workspace.open(open_item("/tmp/a.zsh", "FOO=1\n"));
        workspace.close(&uri("/tmp/a.zsh"));

        assert!(workspace.symbols(&uri("/tmp/a.zsh")).is_none());
        assert!(workspace.folding_ranges(&uri("/tmp/a.zsh")).is_none());
        assert!(
            workspace
                .references(
                    &uri("/tmp/a.zsh"),
                    Position {
                        line: 0,
                        character: 0,
                    },
                    false,
                )
                .is_none()
        );
    }

    #[test]
    fn open_loads_and_analyzes_imported_files() {
        let dir =
            std::env::temp_dir().join(format!("zsh-ls-workspace-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp directory is created");
        let lib_path = dir.join("lib.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "greet() { echo hi }\n";
        let main_text = "source ./lib.zsh\ngreet\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");

        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let mut workspace = Workspace::default();
        workspace.open(TextDocumentItem {
            uri: main_uri.clone(),
            language_id: "zsh".to_string(),
            version: 1,
            text: main_text.to_string(),
        });

        let symbols = workspace.symbols(&lib_uri).expect("imported file analyzed");
        assert_eq!(symbols[0].name, "greet");

        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 1,
                    character: 1,
                },
                true,
            )
            .expect("imported declaration is found");
        assert_eq!(references.len(), 2);
        assert_eq!(references[0].uri, lib_uri);
        assert_eq!(references[1].uri, main_uri);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_loads_glob_imported_files() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zsh-ls-workspace-glob-test-{}-{stamp}",
            std::process::id()
        ));
        let lib_dir = dir.join("lib");
        std::fs::create_dir_all(&lib_dir).expect("temp directory is created");
        let lib_path = lib_dir.join("helpers.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "from_glob() { echo hi }\n";
        let main_text = "source ./lib/*.zsh\nfrom_glob\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");

        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let mut workspace = Workspace::default();
        workspace.open(TextDocumentItem {
            uri: main_uri.clone(),
            language_id: "zsh".to_string(),
            version: 1,
            text: main_text.to_string(),
        });

        let symbols = workspace
            .symbols(&lib_uri)
            .expect("glob-imported file analyzed");
        assert_eq!(symbols[0].name, "from_glob");

        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 1,
                    character: 1,
                },
                true,
            )
            .expect("glob-imported declaration is found");
        assert_eq!(references.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_keeps_the_client_root_as_client_only() {
        let main_uri = uri("/tmp/a.zsh");
        let mut workspace = Workspace::default();
        workspace.open(open_item("/tmp/a.zsh", "FIRST=1\n"));

        assert_eq!(workspace.documents.client_uris(), [main_uri]);
        assert!(workspace.documents.dependency_uris().is_empty());
    }

    #[test]
    fn close_ignores_dependency_only_documents() {
        let dir = temp_dir("close-dep");
        let lib_path = dir.join("lib.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "from_lib() { :; }\n";
        let main_text = "source ./lib.zsh\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&lib_uri).is_some());
        workspace.close(&lib_uri);

        assert!(workspace.symbols(&lib_uri).is_some());
        assert_eq!(workspace.documents.client_uris(), [main_uri]);
        assert_eq!(workspace.documents.dependency_uris(), [lib_uri]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn change_prunes_dependencies_no_longer_imported() {
        let dir = temp_dir("prune-import");
        let lib_path = dir.join("lib.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "from_lib() { :; }\n";
        let main_text = "source ./lib.zsh\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&lib_uri).is_some());
        assert_eq!(workspace.documents.dependency_uris(), [lib_uri.clone()]);

        workspace
            .change(change_params(
                main_path.to_str().expect("utf-8 path"),
                2,
                "true\n",
            ))
            .expect("change applies");

        assert!(workspace.symbols(&main_uri).is_some());
        assert!(workspace.symbols(&lib_uri).is_none());
        assert_eq!(workspace.documents.client_uris(), [main_uri]);
        assert!(workspace.documents.dependency_uris().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_a_both_document_reloads_it_from_disk_when_still_imported() {
        let dir = temp_dir("both-lifecycle");
        let lib_path = dir.join("lib.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "from_disk() { :; }\n";
        let main_text = "source ./lib.zsh\nfrom_disk\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&main_path, main_text));
        workspace.open(open_file(&lib_path, "from_client() { :; }\n"));
        assert!(workspace.documents.client_uris().contains(&lib_uri));
        assert!(workspace.documents.dependency_uris().contains(&lib_uri));
        assert_eq!(
            workspace.symbols(&lib_uri).expect("client analysis")[0].name,
            "from_client"
        );

        workspace.close(&lib_uri);
        assert_eq!(
            workspace.symbols(&lib_uri).expect("reloaded analysis")[0].name,
            "from_disk"
        );
        assert_eq!(workspace.documents.client_uris(), [main_uri]);
        assert_eq!(workspace.documents.dependency_uris(), [lib_uri]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_keeps_importers_and_their_dependencies() {
        let dir = temp_dir("weak-component");
        let a_path = dir.join("a.zsh");
        let b_path = dir.join("b.zsh");
        let c_path = dir.join("c.zsh");
        let d_path = dir.join("d.zsh");
        let a_text = "from_a() { :; }\n";
        let b_text = "source ./a.zsh\nsource ./d.zsh\nfrom_a\nfrom_b() { :; }\n";
        let c_text = "source ./b.zsh\nfrom_c() { :; }\n";
        let d_text = "from_d() { :; }\n";
        std::fs::write(&a_path, a_text).expect("a file is written");
        std::fs::write(&b_path, b_text).expect("b file is written");
        std::fs::write(&c_path, c_text).expect("c file is written");
        std::fs::write(&d_path, d_text).expect("d file is written");
        let a_uri = Uri::from_file_path(&a_path).expect("valid a uri");
        let b_uri = Uri::from_file_path(&b_path).expect("valid b uri");
        let c_uri = Uri::from_file_path(&c_path).expect("valid c uri");
        let d_uri = Uri::from_file_path(&d_path).expect("valid d uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&c_path, c_text));
        assert!(workspace.symbols(&a_uri).is_some());
        assert!(workspace.symbols(&b_uri).is_some());
        assert!(workspace.symbols(&d_uri).is_some());
        assert!(workspace.documents.dependency_uris().contains(&a_uri));
        assert!(workspace.documents.dependency_uris().contains(&b_uri));
        assert!(workspace.documents.dependency_uris().contains(&d_uri));

        workspace.open(open_file(&a_path, a_text));
        workspace.close(&c_uri);

        assert!(workspace.symbols(&c_uri).is_none());
        assert!(workspace.symbols(&b_uri).is_some());
        assert!(workspace.symbols(&d_uri).is_some());
        assert_eq!(workspace.documents.client_uris(), [a_uri.clone()]);
        assert!(workspace.documents.dependency_uris().contains(&a_uri));
        assert!(workspace.documents.dependency_uris().contains(&b_uri));
        assert!(workspace.documents.dependency_uris().contains(&d_uri));

        let references = workspace
            .references(
                &a_uri,
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert_eq!(references.len(), 2);
        assert!(references.iter().any(|location| location.uri == b_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_downgrades_both_when_no_importer_remains() {
        let dir = temp_dir("downgrade-both");
        let b_path = dir.join("b.zsh");
        let c_path = dir.join("c.zsh");
        let b_text = "from_b() { :; }\n";
        let c_text = "source ./b.zsh\n";
        std::fs::write(&b_path, b_text).expect("b file is written");
        std::fs::write(&c_path, c_text).expect("c file is written");
        let b_uri = Uri::from_file_path(&b_path).expect("valid b uri");
        let c_uri = Uri::from_file_path(&c_path).expect("valid c uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&c_path, c_text));
        workspace.open(open_file(&b_path, b_text));
        assert!(workspace.documents.dependency_uris().contains(&b_uri));

        workspace.close(&c_uri);

        assert_eq!(workspace.documents.client_uris(), [b_uri.clone()]);
        assert!(workspace.documents.dependency_uris().is_empty());
        assert_eq!(
            workspace.symbols(&b_uri).expect("client analysis")[0].name,
            "from_b"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zsh_ish_filter_matches_known_extensions_and_dotfiles() {
        assert!(is_zsh_ish_file(Path::new("/tmp/a.zsh")));
        assert!(is_zsh_ish_file(Path::new("/tmp/theme.zsh-theme")));
        for name in ZSH_ISH_FILENAMES {
            assert!(is_zsh_ish_file(&Path::new("/tmp").join(name)));
        }
        assert!(!is_zsh_ish_file(Path::new("/tmp/notes.txt")));
        assert!(!is_zsh_ish_file(Path::new("/tmp/zshrc")));
        assert!(!is_zsh_ish_file(Path::new("/tmp/script")));
    }

    #[test]
    fn workspace_scan_loads_all_zsh_files_without_open_documents() {
        let dir = temp_dir("workspace-scan");
        let main_path = dir.join("main.zsh");
        let lib_path = dir.join("lib.zsh");
        let ancestor_path = dir.join("ancestor.zsh");
        let unrelated_path = dir.join("unrelated.zsh");
        let notes_path = dir.join("notes.txt");
        let main_text = "from_main() { :; }\nsource ./lib.zsh\n";
        let lib_text = "from_lib() { :; }\n";
        let ancestor_text = "source ./main.zsh\nfrom_main\n";
        let unrelated_text = "from_unrelated() { :; }\n";
        let notes_text = "from_notes() { :; }\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&ancestor_path, ancestor_text).expect("ancestor file is written");
        std::fs::write(&unrelated_path, unrelated_text).expect("unrelated file is written");
        std::fs::write(&notes_path, notes_text).expect("notes file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let ancestor_uri = Uri::from_file_path(&ancestor_path).expect("valid ancestor uri");
        let unrelated_uri = Uri::from_file_path(&unrelated_path).expect("valid unrelated uri");
        let notes_uri = Uri::from_file_path(&notes_path).expect("valid notes uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);

        workspace.scan_workspace_roots();

        assert!(workspace.documents.client_uris().is_empty());
        assert!(workspace.symbols(&main_uri).is_some());
        assert!(workspace.symbols(&lib_uri).is_some());
        assert!(workspace.symbols(&ancestor_uri).is_some());
        assert!(workspace.symbols(&unrelated_uri).is_some());
        assert!(workspace.symbols(&notes_uri).is_none());

        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert!(
            references
                .iter()
                .any(|location| location.uri == ancestor_uri)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_a_document_does_not_rescan_workspace_roots() {
        let dir = temp_dir("second-open");
        let a_path = dir.join("a.zsh");
        let b_path = dir.join("b.zsh");
        let c_path = dir.join("c.zsh");
        let a_text = "from_a() { :; }\n";
        let b_text = "from_b() { :; }\n";
        let c_text = "source ./b.zsh\nfrom_b\n";
        std::fs::write(&a_path, a_text).expect("a file is written");
        std::fs::write(&b_path, b_text).expect("b file is written");
        std::fs::write(&c_path, c_text).expect("c file is written");
        let b_uri = Uri::from_file_path(&b_path).expect("valid b uri");
        let c_uri = Uri::from_file_path(&c_path).expect("valid c uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);

        workspace.open(open_file(&a_path, a_text));
        assert!(workspace.symbols(&b_uri).is_none());
        assert!(workspace.symbols(&c_uri).is_none());

        workspace.open(open_file(&b_path, b_text));
        assert!(workspace.symbols(&c_uri).is_none());

        workspace.scan_workspace_roots();
        assert!(workspace.symbols(&c_uri).is_some());
        let references = workspace
            .references(
                &b_uri,
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert!(references.iter().any(|location| location.uri == c_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_added_file_becomes_an_ancestor_and_is_kept() {
        let dir = temp_dir("watched-add");
        let main_path = dir.join("main.zsh");
        let added_path = dir.join("added.zsh");
        let main_text = "from_main() { :; }\n";
        let added_text = "source ./main.zsh\nfrom_main\nfrom_added() { :; }\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let added_uri = Uri::from_file_path(&added_path).expect("valid added uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&main_path, main_text));

        std::fs::write(&added_path, added_text).expect("added file is written");
        workspace
            .watched_files_changed([FileEvent::new(added_uri.clone(), FileChangeType::CREATED)]);

        let symbols = workspace.symbols(&added_uri).expect("added file analyzed");
        assert!(symbols.iter().any(|symbol| symbol.name == "from_added"));
        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert!(references.iter().any(|location| location.uri == added_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_changed_pruned_file_is_loaded_and_reanalyzed() {
        let dir = temp_dir("watched-changed-pruned");
        let main_path = dir.join("main.zsh");
        let ancestor_path = dir.join("ancestor.zsh");
        let main_text = "from_main() { :; }\n";
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let ancestor_uri = Uri::from_file_path(&ancestor_path).expect("valid ancestor uri");
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&ancestor_path, "unrelated=1\n").expect("ancestor file is written");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&ancestor_uri).is_none());

        std::fs::write(
            &ancestor_path,
            "source ./main.zsh\nfrom_main\nfrom_ancestor() { :; }\n",
        )
        .expect("ancestor file is updated");
        workspace.watched_files_changed([FileEvent::new(
            ancestor_uri.clone(),
            FileChangeType::CHANGED,
        )]);

        let symbols = workspace
            .symbols(&ancestor_uri)
            .expect("changed file analyzed");
        assert!(symbols.iter().any(|symbol| symbol.name == "from_ancestor"));
        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert!(
            references
                .iter()
                .any(|location| location.uri == ancestor_uri)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_changed_dependency_reloads_from_disk() {
        let dir = temp_dir("watched-changed-dep");
        let main_path = dir.join("main.zsh");
        let lib_path = dir.join("lib.zsh");
        let main_text = "source ./lib.zsh\nfrom_lib\n";
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&lib_path, "from_lib() { :; }\n").expect("lib file is written");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&main_path, main_text));
        assert_eq!(
            workspace.symbols(&lib_uri).expect("lib analyzed")[0].name,
            "from_lib"
        );

        std::fs::write(&lib_path, "from_updated_lib() { :; }\n").expect("lib file is updated");
        workspace.watched_files_changed([FileEvent::new(lib_uri.clone(), FileChangeType::CHANGED)]);

        assert_eq!(
            workspace.symbols(&lib_uri).expect("lib reloaded")[0].name,
            "from_updated_lib"
        );
        assert!(workspace.documents.dependency_uris().contains(&lib_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_deleted_file_keeps_its_workspace_sibling_loaded() {
        let dir = temp_dir("watched-delete");
        let main_path = dir.join("main.zsh");
        let lib_path = dir.join("lib.zsh");
        let leaf_path = dir.join("leaf.zsh");
        let main_text = "source ./lib.zsh\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&lib_path, "source ./leaf.zsh\n").expect("lib file is written");
        std::fs::write(&leaf_path, "from_leaf() { :; }\n").expect("leaf file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let leaf_uri = Uri::from_file_path(&leaf_path).expect("valid leaf uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&lib_uri).is_some());
        assert!(workspace.symbols(&leaf_uri).is_some());

        std::fs::remove_file(&lib_path).expect("lib file is removed");
        workspace.watched_files_changed([FileEvent::new(lib_uri.clone(), FileChangeType::DELETED)]);

        assert!(workspace.symbols(&lib_uri).is_none());
        assert!(workspace.symbols(&leaf_uri).is_some());
        assert!(workspace.symbols(&main_uri).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_changed_client_document_keeps_client_contents() {
        let dir = temp_dir("watched-client");
        let main_path = dir.join("main.zsh");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        std::fs::write(&main_path, "disk=1\n").expect("main file is written");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&main_path, "client=1\n"));

        std::fs::write(&main_path, "disk=2\n").expect("main file is updated");
        workspace
            .watched_files_changed([FileEvent::new(main_uri.clone(), FileChangeType::CHANGED)]);

        assert_eq!(
            workspace.symbols(&main_uri).expect("client analysis")[0].name,
            "client"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_deleted_both_document_keeps_client_contents() {
        let dir = temp_dir("watched-delete-both");
        let main_path = dir.join("main.zsh");
        let lib_path = dir.join("lib.zsh");
        let main_text = "source ./lib.zsh\nfrom_client\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&lib_path, "from_disk() { :; }\n").expect("lib file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&main_path, main_text));
        workspace.open(open_file(&lib_path, "from_client() { :; }\n"));
        assert!(workspace.documents.client_uris().contains(&lib_uri));
        assert!(workspace.documents.dependency_uris().contains(&lib_uri));

        std::fs::remove_file(&lib_path).expect("lib file is removed");
        workspace.watched_files_changed([FileEvent::new(lib_uri.clone(), FileChangeType::DELETED)]);

        assert_eq!(
            workspace.symbols(&lib_uri).expect("client analysis")[0].name,
            "from_client"
        );
        assert!(workspace.documents.client_uris().contains(&lib_uri));
        assert!(!workspace.documents.dependency_uris().contains(&lib_uri));
        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 1,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert!(references.iter().any(|location| location.uri == lib_uri));
        assert!(references.iter().any(|location| location.uri == main_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_deleted_client_document_keeps_client_contents() {
        let dir = temp_dir("watched-delete-client");
        let lib_path = dir.join("lib.zsh");
        std::fs::write(&lib_path, "disk=1\n").expect("lib file is written");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&lib_path, "client=1\n"));
        assert_eq!(workspace.documents.client_uris(), [lib_uri.clone()]);
        assert_eq!(workspace.documents.dependency_uris(), [lib_uri.clone()]);

        std::fs::remove_file(&lib_path).expect("lib file is removed");
        workspace.watched_files_changed([FileEvent::new(lib_uri.clone(), FileChangeType::DELETED)]);

        assert_eq!(
            workspace.symbols(&lib_uri).expect("client analysis")[0].name,
            "client"
        );
        assert_eq!(workspace.documents.client_uris(), [lib_uri]);
        assert!(workspace.documents.dependency_uris().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_an_imported_dependency_reloads_it() {
        let dir = temp_dir("reload-removed");
        let lib_path = dir.join("lib.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "from_lib() { :; }\n";
        let main_text = "source ./lib.zsh\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&lib_uri).is_some());

        assert!(workspace.documents.unload(&lib_uri).is_some());
        let missing = workspace.analyses.close(&lib_uri);
        workspace.analyze_missing_imports(missing);

        assert!(workspace.symbols(&lib_uri).is_some());
        assert_eq!(workspace.documents.dependency_uris(), [lib_uri]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_added_scans_root_and_analyzes_ancestors() {
        let dir = temp_dir("workspace-added");
        let main_path = dir.join("main.zsh");
        let ancestor_path = dir.join("ancestor.zsh");
        let unrelated_path = dir.join("unrelated.zsh");
        let main_text = "from_main() { :; }\n";
        let ancestor_text = "source ./main.zsh\nfrom_main\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&ancestor_path, ancestor_text).expect("ancestor file is written");
        std::fs::write(&unrelated_path, "from_unrelated() { :; }\n")
            .expect("unrelated file is written");
        let root = Uri::from_file_path(&dir).expect("valid root uri");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let ancestor_uri = Uri::from_file_path(&ancestor_path).expect("valid ancestor uri");
        let unrelated_uri = Uri::from_file_path(&unrelated_path).expect("valid unrelated uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&ancestor_uri).is_none());

        let added = workspace.update_workspace_folders([root.clone()], []);
        workspace.scan_workspace_roots_for(&added);

        assert_eq!(workspace.workspace_roots(), [root]);
        assert!(workspace.symbols(&ancestor_uri).is_some());
        assert!(workspace.symbols(&unrelated_uri).is_some());
        let references = workspace
            .references(
                &main_uri,
                Position {
                    line: 0,
                    character: 1,
                },
                true,
            )
            .expect("references are found");
        assert!(
            references
                .iter()
                .any(|location| location.uri == ancestor_uri)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_removed_unloads_dependencies_and_reloads_descendants() {
        let dir = temp_dir("workspace-removed");
        let root_path = dir.join("workspace");
        let other_path = dir.join("other");
        std::fs::create_dir_all(&root_path).expect("root directory is created");
        std::fs::create_dir_all(&other_path).expect("other directory is created");
        let main_path = root_path.join("main.zsh");
        let desc_path = root_path.join("desc.zsh");
        let both_path = root_path.join("both.zsh");
        let ancestor_path = root_path.join("ancestor.zsh");
        let orphan_path = other_path.join("orphan.zsh");
        let main_text = "from_main() { :; }\nsource ./desc.zsh\nsource ./both.zsh\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&desc_path, "from_desc() { :; }\n").expect("desc file is written");
        std::fs::write(&both_path, "from_disk() { :; }\n").expect("both file is written");
        std::fs::write(
            &ancestor_path,
            "source ./main.zsh\nsource ../other/orphan.zsh\nfrom_main\n",
        )
        .expect("ancestor file is written");
        std::fs::write(&orphan_path, "from_orphan() { :; }\n").expect("orphan file is written");
        let root = Uri::from_file_path(&root_path).expect("valid root uri");
        let desc_uri = Uri::from_file_path(&desc_path).expect("valid desc uri");
        let both_uri = Uri::from_file_path(&both_path).expect("valid both uri");
        let ancestor_uri = Uri::from_file_path(&ancestor_path).expect("valid ancestor uri");
        let orphan_uri = Uri::from_file_path(&orphan_path).expect("valid orphan uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![root.clone()]);

        workspace.open(open_file(&main_path, main_text));
        workspace.open(open_file(&both_path, "from_client() { :; }\n"));
        workspace.scan_workspace_roots();
        assert!(workspace.symbols(&ancestor_uri).is_some());
        assert!(workspace.documents.dependency_uris().contains(&both_uri));

        workspace.update_workspace_folders([], [root]);

        assert!(workspace.workspace_roots().is_empty());
        assert!(workspace.symbols(&ancestor_uri).is_none());
        assert!(workspace.symbols(&orphan_uri).is_none());
        assert!(workspace.symbols(&desc_uri).is_some());
        assert!(workspace.documents.dependency_uris().contains(&desc_uri));
        assert!(workspace.documents.client_uris().contains(&both_uri));
        assert!(!workspace.documents.dependency_uris().contains(&both_uri));
        assert_eq!(
            workspace.symbols(&both_uri).expect("client analysis")[0].name,
            "from_client"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_removed_keeps_dependencies_in_surviving_nested_root() {
        let dir = temp_dir("workspace-nested");
        let child_path = dir.join("child");
        std::fs::create_dir_all(&child_path).expect("child directory is created");
        let main_path = dir.join("main.zsh");
        let lib_path = child_path.join("lib.zsh");
        let main_text = "source ./child/lib.zsh\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&lib_path, "from_lib() { :; }\n").expect("lib file is written");
        let root = Uri::from_file_path(&dir).expect("valid root uri");
        let child_root = Uri::from_file_path(&child_path).expect("valid child root uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![root.clone(), child_root.clone()]);

        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.documents.dependency_uris().contains(&lib_uri));

        workspace.update_workspace_folders([], [root]);

        assert_eq!(workspace.workspace_roots(), [child_root]);
        assert!(workspace.symbols(&lib_uri).is_some());
        assert!(workspace.documents.dependency_uris().contains(&lib_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_the_last_open_document_prunes_all_dependencies() {
        let dir = temp_dir("close-last");
        let lib_path = dir.join("lib.zsh");
        let main_path = dir.join("main.zsh");
        let lib_text = "from_lib() { :; }\n";
        let main_text = "source ./lib.zsh\n";
        std::fs::write(&lib_path, lib_text).expect("lib file is written");
        std::fs::write(&main_path, main_text).expect("main file is written");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let lib_uri = Uri::from_file_path(&lib_path).expect("valid lib uri");
        let mut workspace = Workspace::default();

        workspace.open(open_file(&main_path, main_text));
        assert!(workspace.symbols(&lib_uri).is_some());
        workspace.close(&main_uri);

        assert!(workspace.documents.client_uris().is_empty());
        assert!(workspace.documents.dependency_uris().is_empty());
        assert!(workspace.symbols(&lib_uri).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_scan_records_diagnostics_without_open_documents() {
        let dir = temp_dir("scan-diagnostics");
        let broken_path = dir.join("broken.zsh");
        std::fs::write(&broken_path, "echo )\n").expect("broken file is written");
        let broken_uri = Uri::from_file_path(&broken_path).expect("valid broken uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);

        workspace.scan_workspace_roots();

        assert!(workspace.documents.client_uris().is_empty());
        assert_eq!(
            workspace
                .diagnostics(&broken_uri)
                .expect("diagnostics recorded")
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_an_unimported_workspace_document_reloads_disk_contents() {
        let dir = temp_dir("close-workspace-root");
        let path = dir.join("main.zsh");
        std::fs::write(&path, "echo )\n").expect("disk file is written");
        let file_uri = Uri::from_file_path(&path).expect("valid file uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);
        workspace.open(open_file(&path, "echo ok\n"));
        assert_eq!(workspace.documents.client_uris(), [file_uri.clone()]);
        assert_eq!(workspace.documents.dependency_uris(), [file_uri.clone()]);
        assert!(
            workspace
                .diagnostics(&file_uri)
                .expect("client diagnostics")
                .is_empty()
        );

        workspace.close(&file_uri);

        assert!(workspace.documents.client_uris().is_empty());
        assert_eq!(workspace.documents.dependency_uris(), [file_uri.clone()]);
        assert_eq!(
            workspace
                .diagnostics(&file_uri)
                .expect("disk diagnostics")
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_events_update_workspace_without_open_documents() {
        let dir = temp_dir("watched-no-open");
        let path = dir.join("main.zsh");
        let file_uri = Uri::from_file_path(&path).expect("valid file uri");
        let mut workspace = Workspace::default();
        workspace.set_workspace_roots(vec![
            Uri::from_file_path(&dir).expect("valid workspace root"),
        ]);

        std::fs::write(&path, "echo )\n").expect("broken file is written");
        workspace
            .watched_files_changed([FileEvent::new(file_uri.clone(), FileChangeType::CREATED)]);
        assert!(workspace.documents.client_uris().is_empty());
        assert_eq!(
            workspace
                .diagnostics(&file_uri)
                .expect("created file analyzed")
                .len(),
            1
        );

        std::fs::write(&path, "echo ok\n").expect("file is fixed");
        workspace
            .watched_files_changed([FileEvent::new(file_uri.clone(), FileChangeType::CHANGED)]);
        assert!(
            workspace
                .diagnostics(&file_uri)
                .expect("changed file reloaded")
                .is_empty()
        );

        std::fs::remove_file(&path).expect("file is removed");
        workspace
            .watched_files_changed([FileEvent::new(file_uri.clone(), FileChangeType::DELETED)]);
        assert!(workspace.symbols(&file_uri).is_none());
        assert!(!workspace.documents.uris().contains(&file_uri));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
