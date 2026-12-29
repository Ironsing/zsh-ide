//! Implements the language server: responds to LSP requests and handles LSP notifications.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock, RwLockWriteGuard};

use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::request::{GotoDeclarationParams, GotoDeclarationResponse};
use tower_lsp_server::ls_types::{
    DeclarationCapability, Diagnostic, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
    DidChangeWatchedFilesRegistrationOptions, DidChangeWorkspaceFoldersParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DocumentHighlight,
    DocumentHighlightParams, DocumentSymbolParams, DocumentSymbolResponse, FileSystemWatcher,
    FoldingRange, FoldingRangeParams, FoldingRangeProviderCapability, GlobPattern,
    GotoDefinitionParams, GotoDefinitionResponse, InitializeParams, InitializeResult,
    InitializedParams, Location, OneOf, ReferenceParams, Registration, RelativePattern,
    RenameParams, ServerCapabilities, ServerInfo, TextDocumentSyncCapability, TextDocumentSyncKind,
    Unregistration, Uri, WatchKind, WorkspaceEdit, WorkspaceFoldersServerCapabilities,
    WorkspaceServerCapabilities,
};
use tower_lsp_server::{Client, LanguageServer};

use crate::workspace::{Workspace, ZSH_ISH_EXTENSIONS, ZSH_ISH_FILENAMES};

const WATCHED_FILES_METHOD: &str = "workspace/didChangeWatchedFiles";
const WATCHED_FILES_REGISTRATION_ID: &str = "zsh-ide-watched-files";

/// The language server.
#[derive(Debug, Default)]
pub struct Server {
    /// Handle for server-to-client requests such as dynamic registration.
    client: Option<Client>,

    /// Documents and analyses. Behind a lock because `LanguageServer`
    /// implementers have to be ```Send + Sync + `static.```
    workspace: RwLock<Workspace>,

    /// The most recently published diagnostics for each URI.
    published_diagnostics: Mutex<HashMap<Uri, Vec<Diagnostic>>>,

    /// Whether the client supports dynamic watched-file registration.
    watched_files_dynamic_registration: AtomicBool,

    /// Whether the client supports relative watched-file patterns.
    relative_pattern_support: AtomicBool,
}

impl Server {
    /// Create a server with no client handle and no open documents.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a server with a handle for communicating with the client.
    pub fn with_client(client: Client) -> Self {
        Self {
            client: Some(client),
            ..Self::default()
        }
    }

    /// Lock the workspace, panicking only if a previous handler panicked while
    /// holding the write lock.
    fn workspace(&self) -> RwLockWriteGuard<'_, Workspace> {
        self.workspace.write().expect("workspace lock poisoned")
    }

    /// Publishes `diagnostics` for `uri`, if a client is connected.
    async fn publish_diagnostics(&self, uri: Uri, diagnostics: Vec<Diagnostic>) {
        let Some(client) = &self.client else {
            return;
        };
        client.publish_diagnostics(uri, diagnostics, None).await;
    }

    /// Publishes diagnostics for currently loaded documents when they changed,
    /// and clears diagnostics for URIs that are no longer loaded.
    async fn sync_diagnostics(&self) {
        let current = {
            let workspace = self.workspace.read().expect("workspace lock poisoned");
            workspace
                .uris()
                .into_iter()
                .map(|uri| {
                    let diagnostics = workspace.diagnostics(&uri).unwrap_or_default();
                    (uri, diagnostics)
                })
                .collect()
        };

        let (removed, changed) = {
            let mut published = self
                .published_diagnostics
                .lock()
                .expect("published diagnostics lock poisoned");
            diagnostics_to_publish(&mut published, current)
        };

        for uri in removed {
            self.publish_diagnostics(uri, Vec::new()).await;
        }
        for (uri, diagnostics) in changed {
            self.publish_diagnostics(uri, diagnostics).await;
        }
    }

    /// Registers watched-file notifications for `roots`, optionally replacing
    /// an existing registration first.
    async fn register_watched_files(&self, roots: &[Uri], replace: bool) {
        let Some(client) = &self.client else {
            return;
        };
        if replace {
            let unregistration = Unregistration {
                id: WATCHED_FILES_REGISTRATION_ID.to_string(),
                method: WATCHED_FILES_METHOD.to_string(),
            };
            if let Err(err) = client.unregister_capability(vec![unregistration]).await {
                eprintln!("zsh-lsp: ignoring watched-file unregistration failure: {err}");
            }
        }
        if roots.is_empty() {
            return;
        }

        let watchers =
            zsh_ish_watchers(roots, self.relative_pattern_support.load(Ordering::Relaxed));
        let options = DidChangeWatchedFilesRegistrationOptions { watchers };
        let Ok(register_options) = serde_json::to_value(options) else {
            return;
        };
        let registration = Registration {
            id: WATCHED_FILES_REGISTRATION_ID.to_string(),
            method: WATCHED_FILES_METHOD.to_string(),
            register_options: Some(register_options),
        };
        if let Err(err) = client.register_capability(vec![registration]).await {
            eprintln!("zsh-lsp: ignoring watched-file registration failure: {err}");
        }
    }
}

impl LanguageServer for Server {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        self.workspace()
            .set_workspace_roots(workspace_roots(&params));
        let (dynamic_registration, relative_pattern_support) = watched_file_capabilities(&params);
        self.watched_files_dynamic_registration
            .store(dynamic_registration, Ordering::Relaxed);
        self.relative_pattern_support
            .store(relative_pattern_support, Ordering::Relaxed);

        Ok(InitializeResult {
            capabilities: server_capabilities(),
            server_info: Some(ServerInfo {
                name: env!("CARGO_PKG_NAME").to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            ..Default::default()
        })
    }

    async fn initialized(&self, _params: InitializedParams) {
        let roots = self
            .workspace
            .read()
            .expect("workspace lock poisoned")
            .workspace_roots()
            .to_vec();
        if self
            .watched_files_dynamic_registration
            .load(Ordering::Relaxed)
        {
            self.register_watched_files(&roots, false).await;
        }
        self.workspace().scan_workspace_roots();
        self.sync_diagnostics().await;
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        let added: Vec<Uri> = params
            .event
            .added
            .into_iter()
            .map(|folder| folder.uri)
            .collect();
        let removed: Vec<Uri> = params
            .event
            .removed
            .into_iter()
            .map(|folder| folder.uri)
            .collect();
        let has_removed = !removed.is_empty();
        let (roots, effective_added) = {
            let mut workspace = self.workspace();
            let effective_added = workspace.update_workspace_folders(added, removed);
            (workspace.workspace_roots().to_vec(), effective_added)
        };
        if (!effective_added.is_empty() || has_removed)
            && self
                .watched_files_dynamic_registration
                .load(Ordering::Relaxed)
        {
            self.register_watched_files(&roots, true).await;
        }
        self.workspace().scan_workspace_roots_for(&effective_added);
        self.sync_diagnostics().await;
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.workspace().open(params.text_document);
        self.sync_diagnostics().await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        self.workspace().watched_files_changed(params.changes);
        self.sync_diagnostics().await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        {
            let mut workspace = self.workspace();
            if let Err(err) = workspace.change(params) {
                eprintln!("zsh-lsp: ignoring textDocument/didChange: {err}");
                return;
            }
        }
        self.sync_diagnostics().await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.workspace().close(&params.text_document.uri);
        self.sync_diagnostics().await;
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        Ok(workspace.folding_ranges(&params.text_document.uri))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        let symbols = workspace.symbols(&params.text_document.uri);

        Ok(symbols.map(DocumentSymbolResponse::Nested))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let position = params.text_document_position.position;
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        Ok(workspace.rename(
            &params.text_document_position.text_document.uri,
            position,
            &params.new_name,
        ))
    }

    async fn goto_declaration(
        &self,
        params: GotoDeclarationParams,
    ) -> Result<Option<GotoDeclarationResponse>> {
        let position = params.text_document_position_params.position;
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        Ok(workspace
            .definition(
                &params.text_document_position_params.text_document.uri,
                position,
            )
            .map(GotoDeclarationResponse::Scalar))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let position = params.text_document_position_params.position;
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        Ok(workspace
            .definition(
                &params.text_document_position_params.text_document.uri,
                position,
            )
            .map(GotoDefinitionResponse::Scalar))
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let position = params.text_document_position_params.position;
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        Ok(workspace.document_highlights(
            &params.text_document_position_params.text_document.uri,
            position,
        ))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let position = params.text_document_position.position;
        let workspace = self.workspace.read().expect("workspace lock poisoned");
        Ok(workspace.references(
            &params.text_document_position.text_document.uri,
            position,
            params.context.include_declaration,
        ))
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

/// Updates the published-diagnostics cache and returns URIs to clear and
/// documents whose diagnostics changed.
fn diagnostics_to_publish(
    published: &mut HashMap<Uri, Vec<Diagnostic>>,
    current: Vec<(Uri, Vec<Diagnostic>)>,
) -> (Vec<Uri>, Vec<(Uri, Vec<Diagnostic>)>) {
    let current_uris: HashSet<Uri> = current.iter().map(|(uri, _)| uri.clone()).collect();
    let mut removed: Vec<Uri> = published
        .keys()
        .filter(|uri| !current_uris.contains(*uri))
        .cloned()
        .collect();
    removed.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    for uri in &removed {
        published.remove(uri);
    }

    let mut changed = Vec::new();
    for (uri, diagnostics) in current {
        if published.get(&uri) == Some(&diagnostics) {
            continue;
        }
        published.insert(uri.clone(), diagnostics.clone());
        changed.push((uri, diagnostics));
    }

    (removed, changed)
}

/// Extracts watched-file support flags from initialize parameters.
fn watched_file_capabilities(params: &InitializeParams) -> (bool, bool) {
    let watched_files = params
        .capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.did_change_watched_files.as_ref());
    let dynamic_registration = watched_files
        .and_then(|capability| capability.dynamic_registration)
        .unwrap_or(false);
    let relative_pattern_support = watched_files
        .and_then(|capability| capability.relative_pattern_support)
        .unwrap_or(false);
    (dynamic_registration, relative_pattern_support)
}

/// The static capabilities advertised by the language server.
fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Left(true)),
        definition_provider: Some(OneOf::Left(true)),
        declaration_provider: Some(DeclarationCapability::Simple(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Extracts workspace roots from initialize parameters.
#[allow(deprecated)]
fn workspace_roots(params: &InitializeParams) -> Vec<Uri> {
    if let Some(folders) = params.workspace_folders.as_ref() {
        if !folders.is_empty() {
            return folders.iter().map(|folder| folder.uri.clone()).collect();
        }
    }
    if let Some(root_uri) = params.root_uri.clone() {
        return vec![root_uri];
    }
    params
        .root_path
        .as_deref()
        .and_then(|path| Uri::from_file_path(path))
        .into_iter()
        .collect()
}

/// Watcher patterns for zsh-ish files under workspace roots.
fn zsh_ish_watcher_patterns() -> Vec<String> {
    let mut patterns: Vec<String> = ZSH_ISH_EXTENSIONS
        .iter()
        .map(|extension| format!("**/*.{extension}"))
        .collect();
    patterns.extend(ZSH_ISH_FILENAMES.iter().map(|name| format!("**/{name}")));
    patterns
}

/// Builds watched-file registrations for zsh-ish workspace files.
fn zsh_ish_watchers(roots: &[Uri], relative_pattern_support: bool) -> Vec<FileSystemWatcher> {
    let kind = Some(WatchKind::Create | WatchKind::Change | WatchKind::Delete);
    let patterns = zsh_ish_watcher_patterns();
    let mut watchers = Vec::new();
    if relative_pattern_support {
        for root in roots {
            for pattern in &patterns {
                watchers.push(FileSystemWatcher {
                    glob_pattern: GlobPattern::Relative(RelativePattern {
                        base_uri: OneOf::Right(root.clone()),
                        pattern: pattern.clone(),
                    }),
                    kind,
                });
            }
        }
    } else {
        for pattern in patterns {
            watchers.push(FileSystemWatcher {
                glob_pattern: GlobPattern::String(pattern),
                kind,
            });
        }
    }
    watchers
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::{
        DidCloseTextDocumentParams, DidOpenTextDocumentParams, DocumentHighlightKind,
        FileChangeType, FileEvent, PartialResultParams, Position, Range, ReferenceContext,
        SymbolKind, TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, TextEdit,
        Uri, WorkDoneProgressParams, WorkspaceFolder, WorkspaceFoldersChangeEvent,
    };

    fn uri(path: &str) -> Uri {
        format!("file://{path}").parse().expect("valid uri")
    }

    fn symbol_params(path: &str) -> DocumentSymbolParams {
        DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri(path) },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }

    fn folding_params(path: &str) -> FoldingRangeParams {
        FoldingRangeParams {
            text_document: TextDocumentIdentifier { uri: uri(path) },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }

    fn rename_params(path: &str, line: u32, character: u32, new_name: &str) -> RenameParams {
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri(path) },
                position: Position { line, character },
            },
            new_name: new_name.to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        }
    }

    fn goto_definition_params(path: &str, line: u32, character: u32) -> GotoDefinitionParams {
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri(path) },
                position: Position { line, character },
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }

    fn document_highlight_params(path: &str, line: u32, character: u32) -> DocumentHighlightParams {
        DocumentHighlightParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri(path) },
                position: Position { line, character },
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }

    fn references_params(
        path: &str,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> ReferenceParams {
        ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri(path) },
                position: Position { line, character },
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: ReferenceContext {
                include_declaration,
            },
        }
    }

    fn open(server: &Server, path: &str, text: &str) {
        server.workspace().open(TextDocumentItem {
            uri: uri(path),
            language_id: "zsh".to_string(),
            version: 1,
            text: text.to_string(),
        });
    }

    #[tokio::test]
    async fn did_open_and_close_sync_published_diagnostics() {
        let server = Server::new();
        let a_uri = uri("/tmp/a.zsh");
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: a_uri.clone(),
                    language_id: "zsh".to_string(),
                    version: 1,
                    text: "echo hi\n".to_string(),
                },
            })
            .await;
        assert_eq!(
            server
                .published_diagnostics
                .lock()
                .expect("published diagnostics lock")
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            HashSet::from([a_uri.clone()])
        );

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: a_uri },
            })
            .await;
        assert!(
            server
                .published_diagnostics
                .lock()
                .expect("published diagnostics lock")
                .is_empty()
        );
    }

    #[test]
    fn diagnostics_to_publish_skips_unchanged_and_clears_removed() {
        let mut cache = HashMap::new();
        let file_uri = uri("/tmp/a.zsh");
        let diagnostics = vec![Diagnostic::default()];

        let (removed, changed) =
            diagnostics_to_publish(&mut cache, vec![(file_uri.clone(), diagnostics.clone())]);
        assert!(removed.is_empty());
        assert_eq!(changed.len(), 1);
        assert_eq!(cache.get(&file_uri), Some(&diagnostics));

        let (removed, changed) =
            diagnostics_to_publish(&mut cache, vec![(file_uri.clone(), diagnostics)]);
        assert!(removed.is_empty());
        assert!(changed.is_empty());

        let (removed, changed) = diagnostics_to_publish(&mut cache, Vec::new());
        assert_eq!(removed, [file_uri]);
        assert!(changed.is_empty());
        assert!(cache.is_empty());
    }

    #[tokio::test]
    async fn initialized_scans_workspace_roots_publishes_diagnostics_without_open_documents() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zsh-ls-server-initialized-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp directory is created");
        let file_path = dir.join("broken.zsh");
        std::fs::write(&file_path, "echo )\n").expect("broken file is written");
        let root_uri = Uri::from_file_path(&dir).expect("valid root uri");
        let file_uri = Uri::from_file_path(&file_path).expect("valid file uri");

        let server = Server::new();
        let mut params = InitializeParams::default();
        params.workspace_folders = Some(vec![WorkspaceFolder {
            uri: root_uri,
            name: "project".to_string(),
        }]);
        server
            .initialize(params)
            .await
            .expect("initialize succeeds");
        server.initialized(InitializedParams {}).await;

        {
            let workspace = server.workspace.read().expect("workspace lock");
            assert!(workspace.workspace_roots().len() == 1);
            assert_eq!(workspace.diagnostics(&file_uri).map(|d| d.len()), Some(1));
        }

        let published = server
            .published_diagnostics
            .lock()
            .expect("published diagnostics lock");
        assert_eq!(
            published
                .get(&file_uri)
                .map(|diagnostics| diagnostics.len()),
            Some(1)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn initialize_advertises_document_symbols() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");

        assert_eq!(
            result.capabilities.document_symbol_provider,
            Some(OneOf::Left(true))
        );
    }

    #[tokio::test]
    async fn document_symbol_returns_source_and_alias_symbols() {
        let server = Server::new();
        open(
            &server,
            "/tmp/a.zsh",
            "alias l=lazygit\nsource /nonexistent/zsh-ls-test.zsh\n",
        );

        let response = server
            .document_symbol(symbol_params("/tmp/a.zsh"))
            .await
            .expect("request succeeds");

        let Some(DocumentSymbolResponse::Nested(symbols)) = response else {
            panic!("expected a nested symbol response");
        };

        let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
        assert_eq!(names, ["l", "/nonexistent/zsh-ls-test.zsh"]);
        assert_eq!(symbols[0].kind, SymbolKind::CONSTANT);
        assert_eq!(symbols[1].kind, SymbolKind::MODULE);
    }

    #[tokio::test]
    async fn document_symbol_unknown_document_returns_none() {
        let response = Server::new()
            .document_symbol(symbol_params("/tmp/missing.zsh"))
            .await
            .expect("request succeeds");

        assert!(response.is_none());
    }

    #[tokio::test]
    async fn initialize_advertises_rename() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");

        assert_eq!(result.capabilities.rename_provider, Some(OneOf::Left(true)));
    }

    #[tokio::test]
    async fn rename_returns_workspace_edit_across_files() {
        let server = Server::new();
        open(&server, "/tmp/lib.zsh", "FOO=1\n");
        open(&server, "/tmp/main.zsh", "source ./lib.zsh\necho $FOO\n");

        let edit = server
            .rename(rename_params("/tmp/main.zsh", 1, 6, "BAR"))
            .await
            .expect("request succeeds")
            .expect("rename edit returned");
        let changes = edit.changes.expect("workspace changes returned");

        assert_eq!(changes.len(), 2);
        assert_eq!(
            changes.get(&uri("/tmp/lib.zsh")).expect("lib edits"),
            &[TextEdit {
                range: Range {
                    start: Position {
                        line: 0,
                        character: 0,
                    },
                    end: Position {
                        line: 0,
                        character: 3,
                    },
                },
                new_text: "BAR".to_string(),
            }]
        );
        assert_eq!(
            changes.get(&uri("/tmp/main.zsh")).expect("main edits"),
            &[TextEdit {
                range: Range {
                    start: Position {
                        line: 1,
                        character: 6,
                    },
                    end: Position {
                        line: 1,
                        character: 9,
                    },
                },
                new_text: "BAR".to_string(),
            }]
        );
    }

    #[tokio::test]
    async fn initialize_advertises_definition_and_declaration() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");

        assert_eq!(
            result.capabilities.definition_provider,
            Some(OneOf::Left(true))
        );
        assert_eq!(
            result.capabilities.declaration_provider,
            Some(DeclarationCapability::Simple(true))
        );
    }

    #[tokio::test]
    async fn goto_definition_and_declaration_find_cross_file_declaration() {
        let server = Server::new();
        open(&server, "/tmp/lib.zsh", "FOO=1\n");
        open(&server, "/tmp/main.zsh", "source ./lib.zsh\necho $FOO\n");

        let expected = Location {
            uri: uri("/tmp/lib.zsh"),
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 3,
                },
            },
        };

        let definition = server
            .goto_definition(goto_definition_params("/tmp/main.zsh", 1, 6))
            .await
            .expect("request succeeds");
        assert_eq!(
            definition,
            Some(GotoDefinitionResponse::Scalar(expected.clone()))
        );

        let declaration = server
            .goto_declaration(goto_definition_params("/tmp/main.zsh", 1, 6))
            .await
            .expect("request succeeds");
        assert_eq!(declaration, Some(GotoDeclarationResponse::Scalar(expected)));
    }

    #[tokio::test]
    async fn initialize_advertises_document_highlights() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");

        assert_eq!(
            result.capabilities.document_highlight_provider,
            Some(OneOf::Left(true))
        );
    }

    #[tokio::test]
    async fn document_highlight_returns_only_highlights_in_requested_document() {
        let server = Server::new();
        open(&server, "/tmp/lib.zsh", "FOO=1\n");
        open(&server, "/tmp/main.zsh", "source ./lib.zsh\necho $FOO\n");

        let highlights = server
            .document_highlight(document_highlight_params("/tmp/main.zsh", 1, 6))
            .await
            .expect("request succeeds")
            .expect("highlights are returned");

        assert_eq!(
            highlights,
            [DocumentHighlight {
                range: Range {
                    start: Position {
                        line: 1,
                        character: 6,
                    },
                    end: Position {
                        line: 1,
                        character: 9,
                    },
                },
                kind: Some(DocumentHighlightKind::TEXT),
            }]
        );
    }

    #[tokio::test]
    async fn document_highlight_off_a_name_returns_none() {
        let server = Server::new();
        open(&server, "/tmp/a.zsh", "FOO=bar\necho $FOO\n");

        let response = server
            .document_highlight(document_highlight_params("/tmp/a.zsh", 1, 1))
            .await
            .expect("request succeeds");

        assert!(response.is_none());
    }

    #[tokio::test]
    async fn initialize_advertises_references() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");

        assert_eq!(
            result.capabilities.references_provider,
            Some(OneOf::Left(true))
        );
    }

    #[tokio::test]
    async fn references_return_uses_and_optionally_the_declaration() {
        let server = Server::new();
        open(&server, "/tmp/a.zsh", "FOO=bar\necho $FOO\n");

        let without = server
            .references(references_params("/tmp/a.zsh", 1, 7, false))
            .await
            .expect("request succeeds")
            .expect("references are returned");
        assert_eq!(
            without,
            [Location {
                uri: uri("/tmp/a.zsh"),
                range: Range {
                    start: Position {
                        line: 1,
                        character: 6,
                    },
                    end: Position {
                        line: 1,
                        character: 9,
                    },
                },
            }]
        );

        let with = server
            .references(references_params("/tmp/a.zsh", 1, 7, true))
            .await
            .expect("request succeeds")
            .expect("references are returned");
        assert_eq!(with.len(), 2);
        assert_eq!(
            with[0].range.start,
            Position {
                line: 0,
                character: 0,
            }
        );
    }

    #[tokio::test]
    async fn references_off_a_name_return_none() {
        let server = Server::new();
        open(&server, "/tmp/a.zsh", "FOO=bar\necho $FOO\n");

        let response = server
            .references(references_params("/tmp/a.zsh", 1, 1, false))
            .await
            .expect("request succeeds");
        assert!(response.is_none());
    }

    #[tokio::test]
    async fn references_unknown_document_return_none() {
        let response = Server::new()
            .references(references_params("/tmp/missing.zsh", 0, 0, false))
            .await
            .expect("request succeeds");
        assert!(response.is_none());
    }

    #[tokio::test]
    async fn initialize_advertises_folding_ranges() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");

        assert_eq!(
            result.capabilities.folding_range_provider,
            Some(FoldingRangeProviderCapability::Simple(true))
        );
    }

    #[tokio::test]
    async fn initialize_advertises_workspace_folders() {
        let result = Server::new()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");
        let folders = result
            .capabilities
            .workspace
            .expect("workspace capabilities")
            .workspace_folders
            .expect("workspace folder capabilities");

        assert_eq!(folders.supported, Some(true));
        assert_eq!(folders.change_notifications, Some(OneOf::Left(true)));
    }

    #[tokio::test]
    async fn did_change_workspace_folders_updates_roots_and_scans_added_root() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zsh-ls-server-folders-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp directory is created");
        let main_path = dir.join("main.zsh");
        let ancestor_path = dir.join("ancestor.zsh");
        let main_text = "from_main() { :; }\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        std::fs::write(&ancestor_path, "source ./main.zsh\nfrom_main\n")
            .expect("ancestor file is written");
        let root_uri = Uri::from_file_path(&dir).expect("valid root uri");
        let ancestor_uri = Uri::from_file_path(&ancestor_path).expect("valid ancestor uri");
        let server = Server::new();
        open(
            &server,
            main_path.to_str().expect("utf-8 main path"),
            main_text,
        );
        assert!(
            server
                .workspace
                .read()
                .expect("workspace lock")
                .symbols(&ancestor_uri)
                .is_none()
        );

        server
            .did_change_workspace_folders(DidChangeWorkspaceFoldersParams {
                event: WorkspaceFoldersChangeEvent {
                    added: vec![WorkspaceFolder {
                        uri: root_uri.clone(),
                        name: "project".to_string(),
                    }],
                    removed: Vec::new(),
                },
            })
            .await;

        let workspace = server.workspace.read().expect("workspace lock");
        assert_eq!(workspace.workspace_roots(), [root_uri]);
        assert!(workspace.symbols(&ancestor_uri).is_some());
        drop(workspace);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn initialize_records_workspace_folders() {
        let server = Server::new();
        let root = uri("/tmp/project");
        let mut params = InitializeParams::default();
        params.workspace_folders = Some(vec![WorkspaceFolder {
            uri: root.clone(),
            name: "project".to_string(),
        }]);

        server
            .initialize(params)
            .await
            .expect("initialize succeeds");

        assert_eq!(
            server
                .workspace
                .read()
                .expect("workspace lock")
                .workspace_roots(),
            [root]
        );
    }

    #[tokio::test]
    #[allow(deprecated)]
    async fn initialize_falls_back_to_root_uri() {
        let server = Server::new();
        let root = uri("/tmp/project");
        let mut params = InitializeParams::default();
        params.root_uri = Some(root.clone());

        server
            .initialize(params)
            .await
            .expect("initialize succeeds");

        assert_eq!(
            server
                .workspace
                .read()
                .expect("workspace lock")
                .workspace_roots(),
            [root]
        );
    }

    #[test]
    fn zsh_ish_watchers_cover_extensions_and_dotfiles() {
        let root = uri("/tmp/project");
        let expected = ZSH_ISH_EXTENSIONS.len() + ZSH_ISH_FILENAMES.len();
        let relative = zsh_ish_watchers(std::slice::from_ref(&root), true);
        assert_eq!(relative.len(), expected);
        assert!(relative.iter().all(|watcher| {
            matches!(
                &watcher.glob_pattern,
                GlobPattern::Relative(RelativePattern {
                    base_uri: OneOf::Right(base),
                    ..
                }) if base == &root
            )
        }));
        let patterns: Vec<&str> = relative
            .iter()
            .filter_map(|watcher| match &watcher.glob_pattern {
                GlobPattern::Relative(RelativePattern { pattern, .. }) => Some(pattern.as_str()),
                _ => None,
            })
            .collect();
        assert!(patterns.contains(&"**/*.zsh"));
        assert!(patterns.contains(&"**/*.zsh-theme"));
        assert!(patterns.contains(&"**/.zshrc"));
        assert!(relative.iter().all(|watcher| {
            watcher.kind == Some(WatchKind::Create | WatchKind::Change | WatchKind::Delete)
        }));

        let absolute = zsh_ish_watchers(&[root], false);
        assert_eq!(absolute.len(), expected);
        assert!(
            absolute
                .iter()
                .all(|watcher| matches!(watcher.glob_pattern, GlobPattern::String(_)))
        );
    }

    #[tokio::test]
    async fn did_change_watched_files_analyzes_added_workspace_file() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zsh-ls-server-watch-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp directory is created");
        let main_path = dir.join("main.zsh");
        let added_path = dir.join("added.zsh");
        let main_text = "from_main() { :; }\n";
        std::fs::write(&main_path, main_text).expect("main file is written");
        let root_uri = Uri::from_file_path(&dir).expect("valid root uri");
        let main_uri = Uri::from_file_path(&main_path).expect("valid main uri");
        let added_uri = Uri::from_file_path(&added_path).expect("valid added uri");

        let server = Server::new();
        let mut params = InitializeParams::default();
        params.workspace_folders = Some(vec![WorkspaceFolder {
            uri: root_uri,
            name: "project".to_string(),
        }]);
        server
            .initialize(params)
            .await
            .expect("initialize succeeds");
        server.workspace().open(TextDocumentItem {
            uri: main_uri,
            language_id: "zsh".to_string(),
            version: 1,
            text: main_text.to_string(),
        });

        std::fs::write(&added_path, "source ./main.zsh\nfrom_main\n")
            .expect("added file is written");
        server
            .did_change_watched_files(DidChangeWatchedFilesParams {
                changes: vec![FileEvent::new(added_uri.clone(), FileChangeType::CREATED)],
            })
            .await;

        assert!(
            server
                .workspace
                .read()
                .expect("workspace lock")
                .symbols(&added_uri)
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn folding_range_returns_the_foldable_regions() {
        let server = Server::new();
        open(
            &server,
            "/tmp/a.zsh",
            "foo() {\n  echo hi\n  echo bye\n}\nif true; then\n  echo cond\nfi\n",
        );

        let ranges = server
            .folding_range(folding_params("/tmp/a.zsh"))
            .await
            .expect("request succeeds")
            .expect("ranges are returned");

        assert_eq!(
            ranges,
            [
                // The function body, then the `if` block, in source order.
                FoldingRange {
                    start_line: 0,
                    end_line: 3,
                    ..Default::default()
                },
                FoldingRange {
                    start_line: 4,
                    end_line: 6,
                    ..Default::default()
                },
            ]
        );
    }
}
