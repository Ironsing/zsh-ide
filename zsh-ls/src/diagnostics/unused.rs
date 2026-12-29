//! Reports local variables that are declared but never referenced.

use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity};

use crate::analysis::{AnalysisResults, DerivedAnalyzer};

use super::{DIAGNOSTIC_SOURCE, DerivedDiagnosticAnalyzer};

/// Collects the unused-local diagnostics of one document.
#[derive(Debug, Default)]
pub struct UnusedLocalDiagnosticsAnalyzer {
    diagnostics: Vec<Diagnostic>,
}

impl DerivedDiagnosticAnalyzer for UnusedLocalDiagnosticsAnalyzer {
    fn results(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

impl DerivedAnalyzer for UnusedLocalDiagnosticsAnalyzer {
    fn derive(&mut self, results: &AnalysisResults) {
        self.diagnostics.clear();
        for item in results
            .local_references
            .iter()
            .filter(|item| item.refs.is_empty())
        {
            self.diagnostics.push(Diagnostic {
                range: item.declaration.name.into(),
                severity: Some(DiagnosticSeverity::WARNING),
                source: Some(DIAGNOSTIC_SOURCE.to_string()),
                message: format!("unused local variable `{}`", item.name),
                ..Default::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::references::{Declaration, Extent, ItemReferences, Namespace, Reference};
    use tower_lsp_server::ls_types::{Position, Range, Uri};

    fn uri() -> Uri {
        "file:///tmp/a.zsh".parse().expect("valid uri")
    }

    fn item(name: &str, start: u32, referenced: bool) -> ItemReferences {
        let extent = Extent {
            start: Position::new(0, start),
            end: Position::new(0, start + name.len() as u32),
        };
        ItemReferences {
            namespace: Namespace::Variable,
            name: name.to_string(),
            declaration: Declaration {
                uri: uri(),
                name: extent,
                body: extent,
            },
            refs: if referenced {
                vec![Reference { uri: uri(), extent }]
            } else {
                Vec::new()
            },
        }
    }

    fn derive_items(analyzer: &mut UnusedLocalDiagnosticsAnalyzer, items: Vec<ItemReferences>) {
        let results = AnalysisResults {
            local_references: items,
            ..Default::default()
        };
        analyzer.derive(&results);
    }

    #[test]
    fn unused_local_emits_warning_on_declaration_name() {
        let mut analyzer = UnusedLocalDiagnosticsAnalyzer::default();
        derive_items(&mut analyzer, vec![item("UNUSED", 8, false)]);

        assert_eq!(analyzer.results().len(), 1);
        let diagnostic = &analyzer.results()[0];
        assert_eq!(
            diagnostic.range,
            Range {
                start: Position::new(0, 8),
                end: Position::new(0, 14),
            }
        );
        assert_eq!(diagnostic.message, "unused local variable `UNUSED`");
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(diagnostic.source.as_deref(), Some("zsh-ls"));
    }

    #[test]
    fn referenced_local_emits_no_diagnostic() {
        let mut analyzer = UnusedLocalDiagnosticsAnalyzer::default();
        derive_items(&mut analyzer, vec![item("USED", 8, true)]);

        assert!(analyzer.results().is_empty());
    }

    #[test]
    fn only_unused_locals_are_reported() {
        let mut analyzer = UnusedLocalDiagnosticsAnalyzer::default();
        derive_items(
            &mut analyzer,
            vec![item("USED", 8, true), item("UNUSED", 20, false)],
        );

        let messages: Vec<&str> = analyzer
            .results()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(messages, ["unused local variable `UNUSED`"]);
    }

    #[test]
    fn derive_clears_previous_results() {
        let mut analyzer = UnusedLocalDiagnosticsAnalyzer::default();
        derive_items(&mut analyzer, vec![item("UNUSED", 8, false)]);
        derive_items(&mut analyzer, vec![item("USED", 8, true)]);

        assert!(analyzer.results().is_empty());
    }
}
