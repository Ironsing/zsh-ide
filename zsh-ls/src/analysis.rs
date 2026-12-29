//! Runs the document analyses over a parse tree.
//!
//! Per-node analyses are [`TreeAnalyzer`]s, which are passed each node of the tree
//! in document order. One traversal of the parse tree runs every analyzer.
//! Analyses that need another analysis's completed results run afterward.

pub(crate) mod helpers;

use std::collections::HashMap;

use tower_lsp_server::ls_types::{
    Diagnostic, DocumentHighlight, DocumentHighlightKind, DocumentSymbol, FoldingRange, Location,
    Position, TextEdit, Uri, WorkspaceEdit,
};
use tree_sitter::{Node, Tree, TreeCursor};

use crate::diagnostics::DiagnosticsAnalyzer;
use crate::folding::FoldingAnalyzer;
use crate::references::{
    GlobalReferenceAnalyzer, GlobalReferenceResolver, ImportGraph, ItemReferences,
    LocalReferenceAnalyzer, ReferenceSnapshot,
};
use crate::symbols::SymbolAnalyzer;

/// Facts about the document being analyzed. Passed to analyzers with every node.
#[derive(Clone, Copy, Debug)]
pub struct DocumentContext<'a> {
    uri: &'a Uri,
    text: &'a str,
}

impl<'a> DocumentContext<'a> {
    /// The context for the document at `uri` with the text `text`.
    pub fn new(uri: &'a Uri, text: &'a str) -> Self {
        Self { uri, text }
    }

    /// The URI of the document being analyzed.
    pub fn uri(&self) -> &'a Uri {
        self.uri
    }

    /// The text of the document being analyzed.
    pub fn text(&self) -> &'a str {
        self.text
    }
}

/// The owned results of the tree analyses, available to derived analyses.
///
/// `diagnostics` contains only the diagnostics produced during the tree phase,
/// not derived diagnostics.
#[allow(dead_code)] // Some snapshot fields await derived analyses that consume them.
#[derive(Debug, Clone, Default)]
pub struct AnalysisResults {
    pub folding: Vec<FoldingRange>,
    pub symbols: Vec<DocumentSymbol>,
    pub references: ReferenceSnapshot,
    pub local_references: Vec<ItemReferences>,
    pub diagnostics: Vec<Diagnostic>,
}

/// An analysis that runs after all [`TreeAnalyzer`]s have finished,
/// using their result for more analysis.
pub trait DerivedAnalyzer {
    /// Rebuilds all derived results from the completed tree results.
    fn derive(&mut self, results: &AnalysisResults);
}

/// An analysis that is fed the nodes of one document's tree, in document order.
///
/// The convention is to read an analyzer's findings through a single public method
/// named `results`.
pub trait TreeAnalyzer {
    /// Drops everything learned from the previous tree.
    fn reset(&mut self);

    /// Consumes one node of the document's tree, before its children.
    fn visit(&mut self, node: Node<'_>, context: &DocumentContext<'_>);

    /// Consumes one node of the document's tree, after its children.
    fn leave(&mut self, node: Node<'_>, context: &DocumentContext<'_>);
}

/// The analyses kept for a single document.
#[derive(Debug, Default)]
struct DocumentAnalyses {
    folding: FoldingAnalyzer,
    symbols: SymbolAnalyzer,
    references: GlobalReferenceAnalyzer,
    local_references: LocalReferenceAnalyzer,
    diagnostics: DiagnosticsAnalyzer,
}

/// Maintains the language server's in-memory representation of analysis. Documentes are indexed by URI.
#[derive(Debug, Default)]
pub struct AnalysisStore {
    documents: HashMap<Uri, DocumentAnalyses>,

    /// Cross-document reference resolution.
    resolver: GlobalReferenceResolver,
}

impl AnalysisStore {
    /// Runs every analysis over `tree` and returns import targets that still
    /// need to be analyzed.
    pub fn analyze(&mut self, uri: &Uri, tree: &Tree, text: &str) -> Vec<Uri> {
        let analyses = self.documents.entry(uri.clone()).or_default();
        let context = DocumentContext::new(uri, text);

        {
            let mut analyzers: [&mut dyn TreeAnalyzer; 5] = [
                &mut analyses.folding,
                &mut analyses.symbols,
                &mut analyses.references,
                &mut analyses.local_references,
                &mut analyses.diagnostics,
            ];
            for analyzer in analyzers.iter_mut() {
                analyzer.reset();
            }

            run(tree, &context, &mut analyzers);
        }

        let results = AnalysisResults {
            folding: analyses.folding.results().to_vec(),
            symbols: analyses.symbols.results().to_vec(),
            references: analyses.references.results().snapshot(),
            local_references: analyses.local_references.results().to_vec(),
            diagnostics: analyses.diagnostics.tree_results(),
        };
        analyses.diagnostics.derive(&results);

        self.resolver.update(uri, analyses.references.results())
    }

    /// Closes a document, removing it from the store and returning import
    /// targets that still need to be analyzed.
    pub fn close(&mut self, uri: &Uri) -> Vec<Uri> {
        self.documents.remove(uri);
        self.resolver.remove(uri)
    }

    /// Returns whether `uri` has been analyzed.
    pub fn is_analyzed(&self, uri: &Uri) -> bool {
        self.documents.contains_key(uri)
    }

    /// The directed import graph maintained by reference resolution.
    pub fn import_graph(&self) -> &ImportGraph {
        self.resolver.graph()
    }

    /// The folding ranges found for `uri`.
    pub fn folding_ranges(&self, uri: &Uri) -> Option<&[FoldingRange]> {
        self.documents
            .get(uri)
            .map(|analyses| analyses.folding.results())
    }

    /// The symbols found for `uri`.
    pub fn symbols(&self, uri: &Uri) -> Option<&[DocumentSymbol]> {
        self.documents
            .get(uri)
            .map(|analyses| analyses.symbols.results())
    }

    /// The diagnostics found for `uri`.
    pub fn diagnostics(&self, uri: &Uri) -> Option<Vec<Diagnostic>> {
        self.documents
            .get(uri)
            .map(|analyses| analyses.diagnostics.results())
    }

    /// The resolved reference locations for the item at `position` in `uri`.
    pub fn references_at(
        &self,
        uri: &Uri,
        position: Position,
        include_declaration: bool,
    ) -> Option<Vec<Location>> {
        if let Some(analyses) = self.documents.get(uri) {
            if let Some(locations) =
                analyses
                    .local_references
                    .references_at(uri, position, include_declaration)
            {
                return Some(locations);
            }
        }
        self.resolver
            .references_at(uri, position, include_declaration)
    }

    /// A workspace edit renaming the item at `position` in `uri` to `new_name`.
    pub fn rename_at(
        &self,
        uri: &Uri,
        position: Position,
        new_name: &str,
    ) -> Option<WorkspaceEdit> {
        let locations = self.references_at(uri, position, true)?;
        let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        for location in locations {
            changes.entry(location.uri).or_default().push(TextEdit {
                range: location.range,
                new_text: new_name.to_string(),
            });
        }
        Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        })
    }

    /// The declaration location for the item at `position` in `uri`.
    pub fn definition_at(&self, uri: &Uri, position: Position) -> Option<Location> {
        self.references_at(uri, position, true)?.into_iter().next()
    }

    /// The document highlights for the item at `position` in `uri`.
    pub fn document_highlights(
        &self,
        uri: &Uri,
        position: Position,
    ) -> Option<Vec<DocumentHighlight>> {
        let highlights: Vec<DocumentHighlight> = self
            .references_at(uri, position, true)?
            .into_iter()
            .filter(|location| location.uri == *uri)
            .map(|location| DocumentHighlight {
                range: location.range,
                kind: Some(DocumentHighlightKind::TEXT),
            })
            .collect();
        (!highlights.is_empty()).then_some(highlights)
    }
}

/// Runs every analyzer over the tree, one node at a time.
pub fn run(tree: &Tree, context: &DocumentContext<'_>, analyzers: &mut [&mut dyn TreeAnalyzer]) {
    let mut cursor = tree.walk();
    visit(&mut cursor, context, analyzers);
}

/// Depth-first walk in document order.
fn visit(
    cursor: &mut TreeCursor<'_>,
    context: &DocumentContext<'_>,
    analyzers: &mut [&mut dyn TreeAnalyzer],
) {
    let node = cursor.node();
    for analyzer in analyzers.iter_mut() {
        analyzer.visit(node, context);
    }

    if cursor.goto_first_child() {
        loop {
            visit(cursor, context, analyzers);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        cursor.goto_parent();
    }

    for analyzer in analyzers.iter_mut() {
        analyzer.leave(node, context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::Parser;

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

    #[derive(Default)]
    struct RecordingAnalyzer {
        events: Vec<String>,
    }

    impl TreeAnalyzer for RecordingAnalyzer {
        fn reset(&mut self) {
            self.events.clear();
        }

        fn visit(&mut self, node: Node<'_>, _context: &DocumentContext<'_>) {
            self.events.push(format!("visit {}", node.kind()));
        }

        fn leave(&mut self, node: Node<'_>, _context: &DocumentContext<'_>) {
            self.events.push(format!("leave {}", node.kind()));
        }
    }

    #[test]
    fn leave_runs_after_children() {
        let text = "foo() {\n  echo hi\n}\n";
        let tree = parse(text);
        let uri = uri("/tmp/a.zsh");
        let context = DocumentContext::new(&uri, text);
        let mut analyzer = RecordingAnalyzer::default();
        run(&tree, &context, &mut [&mut analyzer]);

        let events = &analyzer.events;
        let function_visit = events
            .iter()
            .position(|event| event == "visit function_definition")
            .expect("function visited");
        let child_visit = events
            .iter()
            .position(|event| event == "visit command")
            .expect("child visited");
        let function_leave = events
            .iter()
            .position(|event| event == "leave function_definition")
            .expect("function left");

        assert!(function_visit < child_visit);
        assert!(child_visit < function_leave);
        assert_eq!(events.last().map(String::as_str), Some("leave program"));
    }

    fn symbol_names(store: &AnalysisStore, path: &str) -> Vec<String> {
        store
            .symbols(&uri(path))
            .unwrap_or_default()
            .iter()
            .map(|symbol| symbol.name.clone())
            .collect()
    }

    #[test]
    fn analyze_records_both_analyses() {
        let text = "foo() {\n  echo hi\n  echo bye\n}\n";
        let mut store = AnalysisStore::default();
        store.analyze(&uri("/tmp/a.zsh"), &parse(text), text);

        assert_eq!(
            store.folding_ranges(&uri("/tmp/a.zsh")),
            Some(
                &[FoldingRange {
                    start_line: 0,
                    end_line: 3,
                    ..Default::default()
                }][..]
            )
        );
        assert_eq!(symbol_names(&store, "/tmp/a.zsh"), ["foo"]);
    }

    #[test]
    fn analyze_records_diagnostics() {
        let text = "echo hi\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let diagnostics = store.diagnostics(&uri).expect("diagnostics recorded");
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn analyze_concatenates_syntax_and_option_diagnostics() {
        let text = "setopt bogus\necho )\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let diagnostics = store.diagnostics(&uri).expect("diagnostics recorded");
        let messages: Vec<&str> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(messages, ["unexpected `)`", "unknown option `bogus`"]);
    }

    #[test]
    fn analyze_reports_unused_local_diagnostics() {
        let text = "foo() {\n  local UNUSED=1\n}\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let diagnostics = store.diagnostics(&uri).expect("diagnostics recorded");
        let messages: Vec<&str> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(messages, ["unused local variable `UNUSED`"]);
    }

    #[test]
    fn analyze_reports_missing_source_diagnostics() {
        let missing = format!("/zsh-ls-no-such-dir-{}/missing.zsh", std::process::id());
        let text = format!("source {missing}\n");
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(&text), &text);

        let diagnostics = store.diagnostics(&uri).expect("diagnostics recorded");
        let messages: Vec<&str> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(
            messages,
            [format!("sourced file `{missing}` does not exist")]
        );
    }

    #[test]
    fn analyze_clears_stale_option_diagnostics() {
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");

        store.analyze(&uri, &parse("setopt bogus\n"), "setopt bogus\n");
        store.analyze(&uri, &parse("setopt aliases\n"), "setopt aliases\n");

        let diagnostics = store.diagnostics(&uri).expect("diagnostics recorded");
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn analyze_replaces_the_previous_analysis() {
        let mut store = AnalysisStore::default();

        store.analyze(&uri("/tmp/a.zsh"), &parse("FIRST=1\n"), "FIRST=1\n");
        store.analyze(&uri("/tmp/a.zsh"), &parse("SECOND=2\n"), "SECOND=2\n");

        // The stale `FIRST` must not survive the re-run.
        assert_eq!(symbol_names(&store, "/tmp/a.zsh"), ["SECOND"]);
    }

    #[test]
    fn analyze_keeps_documents_apart() {
        let mut store = AnalysisStore::default();

        store.analyze(&uri("/tmp/a.zsh"), &parse("FIRST=1\n"), "FIRST=1\n");
        store.analyze(&uri("/tmp/b.zsh"), &parse("SECOND=2\n"), "SECOND=2\n");

        assert_eq!(symbol_names(&store, "/tmp/a.zsh"), ["FIRST"]);
        assert_eq!(symbol_names(&store, "/tmp/b.zsh"), ["SECOND"]);
    }

    #[test]
    fn analyze_records_references() {
        let text = "FOO=1\necho $FOO\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let references = store
            .references_at(
                &uri,
                Position {
                    line: 1,
                    character: 6,
                },
                true,
            )
            .expect("references recorded");
        assert_eq!(references.len(), 2);
        assert_eq!(
            references[0].range.start,
            Position {
                line: 0,
                character: 0,
            }
        );
        assert_eq!(
            references[1].range.start,
            Position {
                line: 1,
                character: 6,
            }
        );
    }

    #[test]
    fn references_at_distinguishes_local_and_top_level_variables() {
        let text = "FOO=1\nfoo() {\n  local FOO=2\n  echo $FOO\n}\necho $FOO\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let local = store
            .references_at(
                &uri,
                Position {
                    line: 3,
                    character: 9,
                },
                true,
            )
            .expect("local references recorded");
        assert_eq!(
            local,
            [
                Location {
                    uri: uri.clone(),
                    range: tower_lsp_server::ls_types::Range {
                        start: Position {
                            line: 2,
                            character: 8,
                        },
                        end: Position {
                            line: 2,
                            character: 11,
                        },
                    },
                },
                Location {
                    uri: uri.clone(),
                    range: tower_lsp_server::ls_types::Range {
                        start: Position {
                            line: 3,
                            character: 8,
                        },
                        end: Position {
                            line: 3,
                            character: 11,
                        },
                    },
                },
            ]
        );

        let top_level = store
            .references_at(
                &uri,
                Position {
                    line: 5,
                    character: 6,
                },
                true,
            )
            .expect("top-level references recorded");
        assert_eq!(top_level.len(), 2);
        assert_eq!(
            top_level[0].range.start,
            Position {
                line: 0,
                character: 0,
            }
        );
        assert_eq!(
            top_level[1].range.start,
            Position {
                line: 5,
                character: 6,
            }
        );
    }

    #[test]
    fn rename_at_edits_local_declaration_and_references() {
        let text = "foo() {\n  local FOO=2\n  echo $FOO\n}\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let edit = store
            .rename_at(
                &uri,
                Position {
                    line: 2,
                    character: 9,
                },
                "BAR",
            )
            .expect("rename edit recorded");
        let changes = edit.changes.expect("workspace changes recorded");
        assert_eq!(
            changes.get(&uri).map(Vec::as_slice),
            Some(
                &[
                    TextEdit {
                        range: tower_lsp_server::ls_types::Range {
                            start: Position {
                                line: 1,
                                character: 8,
                            },
                            end: Position {
                                line: 1,
                                character: 11,
                            },
                        },
                        new_text: "BAR".to_string(),
                    },
                    TextEdit {
                        range: tower_lsp_server::ls_types::Range {
                            start: Position {
                                line: 2,
                                character: 8,
                            },
                            end: Position {
                                line: 2,
                                character: 11,
                            },
                        },
                        new_text: "BAR".to_string(),
                    }
                ][..]
            )
        );
    }

    #[test]
    fn definition_at_finds_local_declaration() {
        let text = "foo() {\n  local FOO=2\n  echo $FOO\n}\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let definition = store
            .definition_at(
                &uri,
                Position {
                    line: 2,
                    character: 9,
                },
            )
            .expect("definition recorded");
        assert_eq!(
            definition,
            Location {
                uri,
                range: tower_lsp_server::ls_types::Range {
                    start: Position {
                        line: 1,
                        character: 8,
                    },
                    end: Position {
                        line: 1,
                        character: 11,
                    },
                },
            }
        );
    }

    #[test]
    fn rename_at_edits_cross_file_declaration_and_references() {
        let main_uri = uri("/tmp/main.zsh");
        let lib_uri = uri("/tmp/lib.zsh");
        let main_text = "source ./lib.zsh\necho $FOO\n";
        let lib_text = "FOO=1\n";
        let mut store = AnalysisStore::default();
        store.analyze(&lib_uri, &parse(lib_text), lib_text);
        store.analyze(&main_uri, &parse(main_text), main_text);

        let edit = store
            .rename_at(
                &main_uri,
                Position {
                    line: 1,
                    character: 6,
                },
                "BAR",
            )
            .expect("rename edit recorded");
        let changes = edit.changes.expect("workspace changes recorded");
        assert_eq!(changes.len(), 2);
        assert_eq!(
            changes.get(&lib_uri).map(Vec::as_slice),
            Some(
                &[TextEdit {
                    range: tower_lsp_server::ls_types::Range {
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
                }][..]
            )
        );
        assert_eq!(
            changes.get(&main_uri).map(Vec::as_slice),
            Some(
                &[TextEdit {
                    range: tower_lsp_server::ls_types::Range {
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
                }][..]
            )
        );
    }

    #[test]
    fn definition_at_finds_cross_file_declaration() {
        let main_uri = uri("/tmp/main.zsh");
        let lib_uri = uri("/tmp/lib.zsh");
        let main_text = "source ./lib.zsh\necho $FOO\n";
        let lib_text = "FOO=1\n";
        let mut store = AnalysisStore::default();
        store.analyze(&lib_uri, &parse(lib_text), lib_text);
        store.analyze(&main_uri, &parse(main_text), main_text);

        let definition = store
            .definition_at(
                &main_uri,
                Position {
                    line: 1,
                    character: 6,
                },
            )
            .expect("definition recorded");
        assert_eq!(
            definition,
            Location {
                uri: lib_uri,
                range: tower_lsp_server::ls_types::Range {
                    start: Position {
                        line: 0,
                        character: 0,
                    },
                    end: Position {
                        line: 0,
                        character: 3,
                    },
                },
            }
        );
    }

    #[test]
    fn document_highlights_include_only_locations_in_the_requested_document() {
        let main_uri = uri("/tmp/main.zsh");
        let lib_uri = uri("/tmp/lib.zsh");
        let main_text = "source ./lib.zsh\necho $FOO\n";
        let lib_text = "FOO=1\n";
        let mut store = AnalysisStore::default();
        store.analyze(&lib_uri, &parse(lib_text), lib_text);
        store.analyze(&main_uri, &parse(main_text), main_text);

        let highlights = store
            .document_highlights(
                &main_uri,
                Position {
                    line: 1,
                    character: 6,
                },
            )
            .expect("highlights recorded");
        assert_eq!(
            highlights,
            [DocumentHighlight {
                range: tower_lsp_server::ls_types::Range {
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

    #[test]
    fn document_highlights_include_local_declaration_and_references() {
        let text = "foo() {\n  local FOO=2\n  echo $FOO\n}\n";
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse(text), text);

        let highlights = store
            .document_highlights(
                &uri,
                Position {
                    line: 2,
                    character: 9,
                },
            )
            .expect("highlights recorded");
        assert_eq!(highlights.len(), 2);
        assert_eq!(highlights[0].range.start.line, 1);
        assert_eq!(highlights[1].range.start.line, 2);
    }

    #[test]
    fn unanalyzed_document_has_no_results() {
        let store = AnalysisStore::default();
        let uri = uri("/tmp/missing.zsh");

        assert!(store.symbols(&uri).is_none());
        assert!(store.folding_ranges(&uri).is_none());
        assert!(store.diagnostics(&uri).is_none());
        assert!(
            store
                .references_at(
                    &uri,
                    Position {
                        line: 0,
                        character: 0,
                    },
                    false,
                )
                .is_none()
        );
        assert!(
            store
                .rename_at(
                    &uri,
                    Position {
                        line: 0,
                        character: 0,
                    },
                    "BAR",
                )
                .is_none()
        );
        assert!(
            store
                .definition_at(
                    &uri,
                    Position {
                        line: 0,
                        character: 0,
                    },
                )
                .is_none()
        );
        assert!(
            store
                .document_highlights(
                    &uri,
                    Position {
                        line: 0,
                        character: 0,
                    },
                )
                .is_none()
        );
    }

    #[test]
    fn close_forgets_the_document() {
        let mut store = AnalysisStore::default();
        let uri = uri("/tmp/a.zsh");
        store.analyze(&uri, &parse("FIRST=1\n"), "FIRST=1\n");

        let _ = store.close(&uri);

        assert!(store.symbols(&uri).is_none());
    }

    #[test]
    fn close_returns_missing_imports_from_remaining_documents() {
        let mut store = AnalysisStore::default();
        let main_uri = uri("/tmp/main.zsh");
        let lib_uri = uri("/tmp/lib.zsh");
        store.analyze(
            &main_uri,
            &parse("source ./lib.zsh\n"),
            "source ./lib.zsh\n",
        );
        store.analyze(
            &lib_uri,
            &parse("from_lib() { :; }\n"),
            "from_lib() { :; }\n",
        );

        assert_eq!(store.close(&lib_uri), [lib_uri]);
    }
}
