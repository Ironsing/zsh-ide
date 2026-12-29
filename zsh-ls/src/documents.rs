//! Maintains the language server's in-memory representation of loaded documents.
//!
//! Documents are indexed by URI and each records its [`Provenance`]: whether it
//! is open in the client, loaded as a dependency through an import, or both.
//! Client documents are synchronized through `didOpen`, `didChange`, and
//! `didClose`; dependency documents are `load`ed and `unload`ed by import
//! resolution. Client contents always take precedence when a URI has both
//! provenances.

use std::collections::HashMap;
use std::fmt;
use std::fs;

use tower_lsp_server::ls_types::{DidChangeTextDocumentParams, TextDocumentItem, Uri};
use tree_sitter::{Parser, Tree};

/// What caused a document to be loaded: the LSP client, an import, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provenance {
    /// Open in the client only.
    Client,
    /// Loaded as a dependency only.
    Dependency,
    /// Both open in the client and loaded as a dependency.
    Both,
}

impl Provenance {
    /// Whether the document is open in the client.
    fn has_client(self) -> bool {
        matches!(self, Self::Client | Self::Both)
    }

    /// Whether the document is loaded as a dependency.
    fn has_dependency(self) -> bool {
        matches!(self, Self::Dependency | Self::Both)
    }

    /// Records client provenance on top of this provenance.
    fn with_client(self) -> Self {
        if self.has_dependency() {
            Self::Both
        } else {
            Self::Client
        }
    }

    /// Records dependency provenance on top of this provenance.
    fn with_dependency(self) -> Self {
        if self.has_client() {
            Self::Both
        } else {
            Self::Dependency
        }
    }
}

/// The server's current representation of a loaded text document.
///
/// Contents are mutable only while the document has client provenance. A
/// dependency loaded from disk is an immutable snapshot.
#[derive(Debug, Clone)]
pub struct Document {
    /// The document's complete text, preserved verbatim.
    pub text: String,

    /// The client's version number for this document, or `0` when loaded
    /// without a client version.
    pub version: i32,

    /// The parsed syntax tree for `text`. Completely re-parsed on every change.
    pub tree: Tree,

    /// Why this document is loaded.
    provenance: Provenance,
}

/// Stores the documents currently known to the server and their provenance.
pub struct DocumentStore {
    documents: HashMap<Uri, Document>,

    /// Parser reused across documents, set to the zsh grammar.
    parser: Parser,
}

/// An error encountered while synchronizing a client document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncError {
    /// A change notification was received for a document that is not loaded.
    UnknownDocument,
    /// A change notification was received for a dependency-only document.
    NotClient,
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::UnknownDocument => write!(f, "document is not loaded"),
            SyncError::NotClient => write!(f, "document is not open in the client"),
        }
    }
}

impl std::error::Error for SyncError {}

impl fmt::Debug for DocumentStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Parser` is not `Debug`, so skip it (and future fields) explicitly.
        f.debug_struct("DocumentStore")
            .field("documents", &self.documents)
            .finish_non_exhaustive()
    }
}

impl Default for DocumentStore {
    fn default() -> Self {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_zsh::LANGUAGE.into())
            .expect("zsh grammar is valid");
        Self {
            documents: HashMap::new(),
            parser,
        }
    }
}

impl DocumentStore {
    /// Opens a document from the client.
    ///
    /// The client's text and version replace any existing contents. If the URI
    /// was already loaded as a dependency, its provenance becomes `Both`; an
    /// already client-open document remains `Client`.
    ///
    /// Returns the previous document, if one existed.
    pub fn open(&mut self, item: TextDocumentItem) -> Option<Document> {
        let provenance = self
            .documents
            .get(&item.uri)
            .map_or(Provenance::Client, |document| {
                document.provenance.with_client()
            });
        let tree = Self::parse(&mut self.parser, &item.text);
        let previous = self.documents.insert(
            item.uri,
            Document {
                text: item.text,
                version: item.version,
                tree,
                provenance,
            },
        );
        self.trace("didOpen");
        previous
    }

    /// Closes a client document.
    ///
    /// A `Client` document is removed entirely and returned. A `Both` document
    /// is removed and immediately reloaded from disk as a `Dependency`, so its
    /// workspace or import backing is retained; if the disk reload fails, it
    /// stays removed. A dependency-only document has no client provenance and
    /// is left unchanged.
    ///
    /// Returns the removed client document, or `None` if the URI was not
    /// client-open.
    pub fn close(&mut self, uri: &Uri) -> Option<Document> {
        let document = self.documents.get(uri)?;
        if !document.provenance.has_client() {
            return None;
        }
        let had_dependency = document.provenance.has_dependency();

        let removed = self.documents.remove(uri);
        if removed.is_some() {
            self.trace("didClose");
        }
        if had_dependency {
            self.load(uri);
        }
        removed
    }

    /// Applies a change notification to a client-open document.
    ///
    /// Only full-document replacements are supported. If multiple content
    /// changes are supplied, only the last one is used.
    ///
    /// Notifications with a version older than the stored version are
    /// silently ignored.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::UnknownDocument`] if no document is loaded for the
    /// URI, and [`SyncError::NotClient`] if it is loaded only as a dependency.
    pub fn change(&mut self, params: DidChangeTextDocumentParams) -> Result<(), SyncError> {
        let doc = self
            .documents
            .get_mut(&params.text_document.uri)
            .ok_or(SyncError::UnknownDocument)?;

        if !doc.provenance.has_client() {
            return Err(SyncError::NotClient);
        }

        if params.text_document.version < doc.version {
            return Ok(());
        }

        if let Some(change) = params.content_changes.last() {
            doc.text.clone_from(&change.text);
            doc.tree = Self::parse(&mut self.parser, &doc.text);
        }

        doc.version = params.text_document.version;
        self.trace("didChange");
        Ok(())
    }

    /// Parses `text` in full, returning the parse tree.
    /// Takes `&mut Parser` rather than `&mut self` so callers can
    /// borrow the parser and the document map as disjoint fields.
    fn parse(parser: &mut Parser, text: &str) -> Tree {
        parser
            .parse(text, None)
            .expect("tree-sitter returns a tree once a language is set")
    }

    /// Returns a reference to a loaded document.
    ///
    /// Returns `None` if no document with the given URI exists.
    pub fn get(&self, uri: &Uri) -> Option<&Document> {
        self.documents.get(uri)
    }

    /// Loads `uri` as a dependency.
    ///
    /// If `uri` is already loaded, its contents are kept and dependency
    /// provenance is recorded instead: a `Client` document becomes `Both`. An
    /// existing dependency is returned unchanged. Otherwise, a `file:` URI is
    /// read from disk and parsed with version `0` and `Dependency` provenance.
    ///
    /// Returns `None` for non-file, missing, or unreadable documents.
    pub fn load(&mut self, uri: &Uri) -> Option<&Document> {
        if let Some(document) = self.documents.get_mut(uri) {
            document.provenance = document.provenance.with_dependency();
            return self.documents.get(uri);
        }

        let path = uri.to_file_path()?;
        let text = fs::read_to_string(path.as_ref()).ok()?;
        let tree = Self::parse(&mut self.parser, &text);
        self.documents.insert(
            uri.clone(),
            Document {
                text,
                version: 0,
                tree,
                provenance: Provenance::Dependency,
            },
        );
        self.get(uri)
    }

    /// Reloads a dependency-only document from disk.
    ///
    /// Returns `false` if `uri` is not loaded, has client provenance, is not a
    /// file URI, or cannot be read. Client contents always take precedence.
    pub fn reload(&mut self, uri: &Uri) -> bool {
        let Some(document) = self.documents.get_mut(uri) else {
            return false;
        };
        if document.provenance.has_client() {
            return false;
        }
        let Some(path) = uri.to_file_path() else {
            return false;
        };
        let Ok(text) = fs::read_to_string(path.as_ref()) else {
            return false;
        };
        document.tree = Self::parse(&mut self.parser, &text);
        document.text = text;
        document.version = 0;
        self.trace("reload");
        true
    }

    /// Returns whether `uri` is open in the client (`Client` or `Both`).
    pub fn is_client_open(&self, uri: &Uri) -> bool {
        self.documents
            .get(uri)
            .is_some_and(|document| document.provenance.has_client())
    }

    /// Removes dependency provenance from `uri`.
    ///
    /// A `Dependency`-only document is removed and returned. A `Both` document
    /// drops back to `Client`, keeping its client contents, and `None` is
    /// returned. `Client`-only and unknown documents are left unchanged.
    pub fn unload(&mut self, uri: &Uri) -> Option<Document> {
        match self.documents.get(uri)?.provenance {
            Provenance::Dependency => {
                let removed = self.documents.remove(uri);
                if removed.is_some() {
                    self.trace("unload");
                }
                removed
            }
            Provenance::Both => {
                if let Some(document) = self.documents.get_mut(uri) {
                    document.provenance = Provenance::Client;
                }
                self.trace("unload");
                None
            }
            Provenance::Client => None,
        }
    }

    /// Returns the URIs of all loaded documents, sorted by URI.
    pub fn uris(&self) -> Vec<Uri> {
        let mut uris: Vec<Uri> = self.documents.keys().cloned().collect();
        uris.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        uris
    }

    /// Returns the URIs of documents open in the client (`Client` or `Both`).
    pub fn client_uris(&self) -> Vec<Uri> {
        self.documents
            .iter()
            .filter(|(_, document)| document.provenance.has_client())
            .map(|(uri, _)| uri.clone())
            .collect()
    }

    /// Returns the URIs of documents loaded as dependencies (`Dependency` or
    /// `Both`).
    pub fn dependency_uris(&self) -> Vec<Uri> {
        self.documents
            .iter()
            .filter(|(_, document)| document.provenance.has_dependency())
            .map(|(uri, _)| uri.clone())
            .collect()
    }

    /// Returns the number of currently stored documents.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Returns whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Writes an event kind, and the store's current contents, to stderr.
    fn trace(&self, event: &str) {
        eprintln!("zsh-lsp: {event}\n{}", self);
    }
}

impl fmt::Display for DocumentStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} loaded document(s)", self.len())?;

        let mut documents: Vec<(&Uri, &Document)> = self.documents.iter().collect();
        documents.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

        for (uri, document) in documents {
            write!(f, "\n  {}", uri.as_str())?;
            write!(f, "\n    provenance: {:?}", document.provenance)?;
            write!(f, "\n    version: {}", document.version)?;
            write!(f, "\n    text ({} bytes):", document.text.len())?;
            for line in document.text.lines() {
                write!(f, "\n      | {line}")?;
            }
        }

        Ok(())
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

    fn open_params(path: &str, version: i32, text: &str) -> TextDocumentItem {
        TextDocumentItem {
            uri: uri(path),
            language_id: "zsh".to_string(),
            version,
            text: text.to_string(),
        }
    }

    fn change_params(path: &str, version: i32, texts: &[&str]) -> DidChangeTextDocumentParams {
        DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri(path),
                version,
            },
            content_changes: texts
                .iter()
                .map(|text| TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: (*text).to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn open_inserts_document() {
        let mut store = DocumentStore::default();
        let previous = store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        assert!(previous.is_none());
        assert_eq!(store.len(), 1);
        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "echo a\n");
        assert_eq!(doc.version, 1);
        assert_eq!(doc.provenance, Provenance::Client);
    }

    #[test]
    fn uris_lists_all_documents_sorted() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/b.zsh", 1, "echo b\n"));
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        assert_eq!(store.uris(), [uri("/tmp/a.zsh"), uri("/tmp/b.zsh")]);
    }

    #[test]
    fn open_parses_tree() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        let root = doc.tree.root_node();
        assert_eq!(root.kind(), "program");
        assert!(!root.has_error());
    }

    #[test]
    fn open_duplicate_returns_previous() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));
        let previous = store.open(open_params("/tmp/a.zsh", 2, "echo b\n"));

        assert_eq!(store.len(), 1);
        let previous = previous.expect("previous document returned");
        assert_eq!(previous.text, "echo a\n");
        assert_eq!(previous.version, 1);
        assert_eq!(previous.provenance, Provenance::Client);
        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "echo b\n");
        assert_eq!(doc.version, 2);
        assert_eq!(doc.provenance, Provenance::Client);
    }

    #[test]
    fn close_removes_document() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        let removed = store.close(&uri("/tmp/a.zsh")).expect("document was open");
        assert_eq!(removed.text, "echo a\n");
        assert_eq!(removed.provenance, Provenance::Client);
        assert!(store.is_empty());
        assert!(store.get(&uri("/tmp/a.zsh")).is_none());
    }

    #[test]
    fn close_unknown_document_returns_none() {
        let mut store = DocumentStore::default();
        assert!(store.close(&uri("/tmp/missing.zsh")).is_none());
    }

    #[test]
    fn change_replaces_full_text() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        store
            .change(change_params("/tmp/a.zsh", 2, &["echo a\necho b\n"]))
            .expect("change applies");

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "echo a\necho b\n");
        assert_eq!(doc.version, 2);
    }

    #[test]
    fn change_reparses_tree() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        let before = store
            .get(&uri("/tmp/a.zsh"))
            .expect("document is open")
            .tree
            .root_node()
            .named_child_count();

        store
            .change(change_params(
                "/tmp/a.zsh",
                2,
                &["echo a\necho b\necho c\n"],
            ))
            .expect("change applies");

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        let root = doc.tree.root_node();
        assert!(!root.has_error());
        assert!(root.named_child_count() > before);
    }

    #[test]
    fn change_multiple_events_last_wins() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        store
            .change(change_params(
                "/tmp/a.zsh",
                2,
                &["intermediate\n", "final\n"],
            ))
            .expect("change applies");

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "final\n");
    }

    #[test]
    fn change_stale_version_is_skipped() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 5, "echo a\n"));

        store
            .change(change_params("/tmp/a.zsh", 4, &["stale\n"]))
            .expect("stale change is ignored without error");

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "echo a\n");
        assert_eq!(doc.version, 5);
    }

    #[test]
    fn change_empty_events_only_bumps_version() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        store
            .change(change_params("/tmp/a.zsh", 2, &[]))
            .expect("change applies");

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "echo a\n");
        assert_eq!(doc.version, 2);
    }

    #[test]
    fn change_unknown_document_errors() {
        let mut store = DocumentStore::default();
        let err = store
            .change(change_params("/tmp/missing.zsh", 1, &["echo a\n"]))
            .expect_err("change on unknown document fails");
        assert_eq!(err, SyncError::UnknownDocument);
    }

    #[test]
    fn text_roundtrips_unicode_and_crlf_verbatim() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo héllo 🌍\n"));

        store
            .change(change_params("/tmp/a.zsh", 2, &["print \"héllo 🌍\"\r\n"]))
            .expect("change applies");

        let doc = store.get(&uri("/tmp/a.zsh")).expect("document is open");
        assert_eq!(doc.text, "print \"héllo 🌍\"\r\n");
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("zsh-ls-doc-test-{}-{name}", std::process::id()))
    }

    fn temp_file(name: &str, text: &str) -> (std::path::PathBuf, Uri) {
        let path = temp_path(name);
        std::fs::write(&path, text).expect("temp file is written");
        let file_uri = Uri::from_file_path(&path).expect("valid file uri");
        (path, file_uri)
    }

    #[test]
    fn load_reads_and_parses_a_dependency() {
        let (path, file_uri) = temp_file("load.zsh", "FOO=1\n");
        let mut store = DocumentStore::default();

        let document = store.load(&file_uri).expect("file is loaded");
        assert_eq!(document.text, "FOO=1\n");
        assert_eq!(document.version, 0);
        assert_eq!(document.tree.root_node().kind(), "program");
        assert_eq!(document.provenance, Provenance::Dependency);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_promotes_a_client_document_to_both_keeping_client_contents() {
        let (path, file_uri) = temp_file("prefer.zsh", "DISK=1\n");
        let mut store = DocumentStore::default();
        store.open(TextDocumentItem {
            uri: file_uri.clone(),
            language_id: "zsh".to_string(),
            version: 7,
            text: "OPEN=1\n".to_string(),
        });

        let document = store.load(&file_uri).expect("open document wins");
        assert_eq!(document.text, "OPEN=1\n");
        assert_eq!(document.version, 7);
        assert_eq!(document.provenance, Provenance::Both);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_keeps_an_existing_dependency_unchanged() {
        let (path, file_uri) = temp_file("cached.zsh", "FIRST=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("file is loaded");
        std::fs::write(&path, "SECOND=2\n").expect("temp file is rewritten");

        let document = store.load(&file_uri).expect("cached dependency returned");
        assert_eq!(document.text, "FIRST=1\n");
        assert_eq!(document.version, 0);
        assert_eq!(document.provenance, Provenance::Dependency);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_returns_none_for_missing_files() {
        let path = temp_path("missing.zsh");
        let _ = std::fs::remove_file(&path);
        let file_uri = Uri::from_file_path(&path).expect("valid file uri");
        let mut store = DocumentStore::default();

        assert!(store.load(&file_uri).is_none());
    }

    #[test]
    fn open_promotes_a_dependency_to_both_with_client_contents() {
        let (path, file_uri) = temp_file("promote.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        assert_eq!(
            store.load(&file_uri).expect("dependency loaded").provenance,
            Provenance::Dependency
        );

        let previous = store
            .open(TextDocumentItem {
                uri: file_uri.clone(),
                language_id: "zsh".to_string(),
                version: 4,
                text: "CLIENT=1\n".to_string(),
            })
            .expect("previous dependency returned");
        assert_eq!(previous.text, "DEP=1\n");
        assert_eq!(previous.provenance, Provenance::Dependency);

        let document = store.get(&file_uri).expect("document remains loaded");
        assert_eq!(document.text, "CLIENT=1\n");
        assert_eq!(document.version, 4);
        assert_eq!(document.provenance, Provenance::Both);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unload_removes_a_dependency_only_document() {
        let (path, file_uri) = temp_file("unload-dep.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");

        let removed = store.unload(&file_uri).expect("dependency removed");
        assert_eq!(removed.text, "DEP=1\n");
        assert_eq!(removed.provenance, Provenance::Dependency);
        assert!(store.get(&file_uri).is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unload_downgrades_a_both_document_to_client() {
        let (path, file_uri) = temp_file("unload-both.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");
        store.open(TextDocumentItem {
            uri: file_uri.clone(),
            language_id: "zsh".to_string(),
            version: 4,
            text: "CLIENT=1\n".to_string(),
        });

        assert!(store.unload(&file_uri).is_none());
        let document = store.get(&file_uri).expect("client document remains");
        assert_eq!(document.text, "CLIENT=1\n");
        assert_eq!(document.version, 4);
        assert_eq!(document.provenance, Provenance::Client);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unload_leaves_a_client_only_document_unchanged() {
        let mut store = DocumentStore::default();
        store.open(open_params("/tmp/a.zsh", 1, "echo a\n"));

        assert!(store.unload(&uri("/tmp/a.zsh")).is_none());
        let document = store.get(&uri("/tmp/a.zsh")).expect("document remains");
        assert_eq!(document.text, "echo a\n");
        assert_eq!(document.provenance, Provenance::Client);
    }

    #[test]
    fn close_reloads_a_both_document_as_a_dependency() {
        let (path, file_uri) = temp_file("close-both.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");
        store.open(TextDocumentItem {
            uri: file_uri.clone(),
            language_id: "zsh".to_string(),
            version: 4,
            text: "CLIENT=1\n".to_string(),
        });

        let removed = store.close(&file_uri).expect("client copy removed");
        assert_eq!(removed.text, "CLIENT=1\n");
        assert_eq!(removed.provenance, Provenance::Both);
        let document = store.get(&file_uri).expect("dependency reloaded");
        assert_eq!(document.text, "DEP=1\n");
        assert_eq!(document.version, 0);
        assert_eq!(document.provenance, Provenance::Dependency);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn close_removes_a_both_document_when_disk_reload_fails() {
        let (path, file_uri) = temp_file("close-both-missing.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");
        store.open(TextDocumentItem {
            uri: file_uri.clone(),
            language_id: "zsh".to_string(),
            version: 4,
            text: "CLIENT=1\n".to_string(),
        });
        std::fs::remove_file(&path).expect("temp file is removed");

        let removed = store.close(&file_uri).expect("client copy removed");
        assert_eq!(removed.text, "CLIENT=1\n");
        assert!(store.get(&file_uri).is_none());
    }

    #[test]
    fn close_leaves_a_dependency_only_document_loaded() {
        let (path, file_uri) = temp_file("close-dep.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");

        assert!(store.close(&file_uri).is_none());
        let document = store.get(&file_uri).expect("dependency remains");
        assert_eq!(document.text, "DEP=1\n");
        assert_eq!(document.version, 0);
        assert_eq!(document.provenance, Provenance::Dependency);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn change_rejects_a_dependency_only_document() {
        let (path, file_uri) = temp_file("change-dep.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: file_uri.clone(),
                version: 1,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "CHANGED=1\n".to_string(),
            }],
        };

        let err = store
            .change(params)
            .expect_err("dependency cannot be changed by the client");
        assert_eq!(err, SyncError::NotClient);
        let document = store.get(&file_uri).expect("dependency remains");
        assert_eq!(document.text, "DEP=1\n");
        assert_eq!(document.version, 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn change_accepts_a_both_document() {
        let (path, file_uri) = temp_file("change-both.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();
        store.load(&file_uri).expect("dependency loaded");
        store.open(TextDocumentItem {
            uri: file_uri.clone(),
            language_id: "zsh".to_string(),
            version: 4,
            text: "CLIENT=1\n".to_string(),
        });
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: file_uri.clone(),
                version: 5,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "UPDATED=1\n".to_string(),
            }],
        };

        store.change(params).expect("both document accepts changes");
        let document = store.get(&file_uri).expect("both document remains");
        assert_eq!(document.text, "UPDATED=1\n");
        assert_eq!(document.version, 5);
        assert_eq!(document.provenance, Provenance::Both);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn role_accessors_track_dependency_transitions() {
        let (path, file_uri) = temp_file("roles.zsh", "DEP=1\n");
        let mut store = DocumentStore::default();

        store.load(&file_uri).expect("dependency loaded");
        assert!(store.client_uris().is_empty());
        assert_eq!(store.dependency_uris(), [file_uri.clone()]);

        store.open(TextDocumentItem {
            uri: file_uri.clone(),
            language_id: "zsh".to_string(),
            version: 3,
            text: "CLIENT=1\n".to_string(),
        });
        assert_eq!(store.client_uris(), [file_uri.clone()]);
        assert_eq!(store.dependency_uris(), [file_uri.clone()]);

        assert!(store.unload(&file_uri).is_none());
        assert_eq!(store.client_uris(), [file_uri.clone()]);
        assert!(store.dependency_uris().is_empty());

        let _ = std::fs::remove_file(&path);
    }
}
