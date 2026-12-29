//! Reports `source` / `.` operands that point to files that do not exist.

use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity};

use crate::analysis::{AnalysisResults, DerivedAnalyzer};
use crate::paths::resolve_source_path;

use super::{DIAGNOSTIC_SOURCE, DerivedDiagnosticAnalyzer};

/// Collects the missing-source diagnostics of one document.
#[derive(Debug, Default)]
pub struct SourceDiagnosticsAnalyzer {
    diagnostics: Vec<Diagnostic>,
}

impl DerivedDiagnosticAnalyzer for SourceDiagnosticsAnalyzer {
    fn results(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

impl DerivedAnalyzer for SourceDiagnosticsAnalyzer {
    fn derive(&mut self, results: &AnalysisResults) {
        self.diagnostics.clear();
        for import in &results.references.imports {
            let Some(source) = import.uri.to_file_path() else {
                continue;
            };
            for operand in &import.paths {
                let Some(target) = resolve_source_path(&source, &operand.path) else {
                    continue;
                };
                if !matches!(target.try_exists(), Ok(false)) {
                    continue;
                }
                self.diagnostics.push(Diagnostic {
                    range: operand.extent.into(),
                    severity: Some(DiagnosticSeverity::WARNING),
                    source: Some(DIAGNOSTIC_SOURCE.to_string()),
                    message: format!("sourced file `{}` does not exist", operand.path),
                    ..Default::default()
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use tower_lsp_server::ls_types::{Position, Range, Uri};

    use super::*;
    use crate::references::{Extent, Import, ImportPath, ReferenceSnapshot};

    fn uri() -> Uri {
        "file:///tmp/a.zsh".parse().expect("valid uri")
    }

    fn import(path: &str, start: u32) -> Import {
        let extent = Extent {
            start: Position::new(0, start),
            end: Position::new(0, start + path.len() as u32),
        };
        Import {
            uri: uri(),
            paths: vec![ImportPath {
                path: path.to_string(),
                extent,
            }],
        }
    }

    fn derive_imports(analyzer: &mut SourceDiagnosticsAnalyzer, imports: Vec<Import>) {
        let results = AnalysisResults {
            references: ReferenceSnapshot {
                imports,
                ..Default::default()
            },
            ..Default::default()
        };
        analyzer.derive(&results);
    }

    fn unique_missing_path() -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "zsh-ls-missing-source-{}-{stamp}.zsh",
            std::process::id()
        ));
        assert!(matches!(path.try_exists(), Ok(false)));
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn missing_source_emits_warning_on_operand() {
        let mut analyzer = SourceDiagnosticsAnalyzer::default();
        let missing = unique_missing_path();
        derive_imports(&mut analyzer, vec![import(&missing, 7)]);

        assert_eq!(analyzer.results().len(), 1);
        let diagnostic = &analyzer.results()[0];
        assert_eq!(
            diagnostic.range,
            Range {
                start: Position::new(0, 7),
                end: Position::new(0, 7 + missing.len() as u32),
            }
        );
        assert_eq!(
            diagnostic.message,
            format!("sourced file `{missing}` does not exist")
        );
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(diagnostic.source.as_deref(), Some("zsh-ls"));
    }

    #[test]
    fn existing_source_emits_no_diagnostic() {
        let existing = std::env::current_exe().expect("current executable exists");
        let existing = existing.to_string_lossy().into_owned();
        let mut analyzer = SourceDiagnosticsAnalyzer::default();
        derive_imports(&mut analyzer, vec![import(&existing, 7)]);

        assert!(analyzer.results().is_empty());
    }

    #[test]
    fn dynamic_and_glob_sources_are_skipped() {
        let mut analyzer = SourceDiagnosticsAnalyzer::default();
        derive_imports(
            &mut analyzer,
            vec![
                import("$UNKNOWN/lib.zsh", 7),
                import("./lib/*.zsh", 7),
                import("${0:A:h}/$name.zsh", 7),
            ],
        );

        assert!(analyzer.results().is_empty());
    }

    #[test]
    fn derive_clears_previous_results() {
        let mut analyzer = SourceDiagnosticsAnalyzer::default();
        let missing = unique_missing_path();
        derive_imports(&mut analyzer, vec![import(&missing, 7)]);
        derive_imports(&mut analyzer, Vec::new());

        assert!(analyzer.results().is_empty());
    }
}
