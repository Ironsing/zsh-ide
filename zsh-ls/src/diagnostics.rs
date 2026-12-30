//! Surfaces diagnostics found in a parsed zsh document.

mod builtins;
mod options;
mod source;
mod syntax;
mod unused;

use std::fmt::Debug;

use tower_lsp_server::ls_types::Diagnostic;
use tree_sitter::Node;

use crate::analysis::{AnalysisResults, DerivedAnalyzer, DocumentContext, TreeAnalyzer};

use builtins::BuiltinDiagnosticsAnalyzer;
use options::OptionDiagnosticsAnalyzer;
use source::SourceDiagnosticsAnalyzer;
use syntax::SyntaxDiagnosticsAnalyzer;
use unused::UnusedLocalDiagnosticsAnalyzer;

/// The source attached to diagnostics.
const DIAGNOSTIC_SOURCE: &str = "zsh-ls";

/// A tree-phase analyzer that produces diagnostics.
trait TreeDiagnosticAnalyzer: TreeAnalyzer + Debug + Send + Sync {
    /// The diagnostics found during the tree phase.
    fn results(&self) -> &[Diagnostic];
}

/// A derived analyzer that produces diagnostics.
trait DerivedDiagnosticAnalyzer: DerivedAnalyzer + Debug + Send + Sync {
    /// The diagnostics found during the derived phase.
    fn results(&self) -> &[Diagnostic];
}

/// A composite that runs all individual diagnostics and exposes them
/// as one result list.
#[derive(Debug)]
pub struct DiagnosticsAnalyzer {
    tree: Vec<Box<dyn TreeDiagnosticAnalyzer>>,
    derived: Vec<Box<dyn DerivedDiagnosticAnalyzer>>,
}

impl Default for DiagnosticsAnalyzer {
    fn default() -> Self {
        Self {
            tree: vec![
                Box::new(SyntaxDiagnosticsAnalyzer::default()),
                Box::new(OptionDiagnosticsAnalyzer::default()),
                Box::new(BuiltinDiagnosticsAnalyzer::default()),
            ],
            derived: vec![
                Box::new(SourceDiagnosticsAnalyzer::default()),
                Box::new(UnusedLocalDiagnosticsAnalyzer::default()),
            ],
        }
    }
}

impl DiagnosticsAnalyzer {
    /// The diagnostics produced by the tree phase only.
    pub fn tree_results(&self) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        for analyzer in &self.tree {
            diagnostics.extend_from_slice(analyzer.results());
        }
        diagnostics
    }

    /// All diagnostics for the analyzed document.
    pub fn results(&self) -> Vec<Diagnostic> {
        let mut diagnostics = self.tree_results();
        for analyzer in &self.derived {
            diagnostics.extend_from_slice(analyzer.results());
        }
        diagnostics
    }
}

impl TreeAnalyzer for DiagnosticsAnalyzer {
    fn reset(&mut self) {
        for analyzer in &mut self.tree {
            analyzer.reset();
        }
    }

    fn visit(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        for analyzer in &mut self.tree {
            analyzer.visit(node, context);
        }
    }

    fn leave(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        for analyzer in &mut self.tree {
            analyzer.leave(node, context);
        }
    }
}

impl DerivedAnalyzer for DiagnosticsAnalyzer {
    fn derive(&mut self, results: &AnalysisResults) {
        for analyzer in &mut self.derived {
            analyzer.derive(results);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use tower_lsp_server::ls_types::Uri;
    use tree_sitter::{Parser, Tree};

    use super::*;
    use crate::analysis::run;
    use crate::references::{GlobalReferenceAnalyzer, LocalReferenceAnalyzer};

    fn parse(text: &str) -> Tree {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_zsh::LANGUAGE.into())
            .expect("zsh grammar is valid");
        parser.parse(text, None).expect("tree is produced")
    }

    fn uri() -> Uri {
        "file:///tmp/a.zsh".parse().expect("valid uri")
    }

    fn unique_missing_path() -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "zsh-ls-composite-missing-{}-{stamp}.zsh",
            std::process::id()
        ));
        assert!(matches!(path.try_exists(), Ok(false)));
        path.to_string_lossy().into_owned()
    }

    fn analyze(text: &str) -> DiagnosticsAnalyzer {
        let tree = parse(text);
        let uri = uri();
        let context = DocumentContext::new(&uri, text);
        let mut diagnostics = DiagnosticsAnalyzer::default();
        let mut references = GlobalReferenceAnalyzer::default();
        let mut local_references = LocalReferenceAnalyzer::default();
        diagnostics.reset();
        references.reset();
        local_references.reset();
        run(
            &tree,
            &context,
            &mut [&mut diagnostics, &mut references, &mut local_references],
        );

        let results = AnalysisResults {
            references: references.results().snapshot(),
            local_references: local_references.results().to_vec(),
            diagnostics: diagnostics.tree_results(),
            ..Default::default()
        };
        diagnostics.derive(&results);
        diagnostics
    }

    fn messages(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect()
    }

    #[test]
    fn results_combine_tree_and_derived_diagnostics_in_order() {
        let missing = unique_missing_path();
        let text = format!(
            "foo() {{\n  local UNUSED=1\n  setopt bogus\n  print -q\n}}\necho )\nsource {missing}\n"
        );
        let expected_missing = format!("sourced file `{missing}` does not exist");
        let diagnostics = analyze(&text);

        assert_eq!(
            messages(&diagnostics.tree_results()),
            [
                "unexpected `)`",
                "unknown option `bogus`",
                "unknown flag `-q` for `print`"
            ]
        );
        assert_eq!(
            messages(&diagnostics.results()),
            [
                "unexpected `)`",
                "unknown option `bogus`",
                "unknown flag `-q` for `print`",
                expected_missing.as_str(),
                "unused local variable `UNUSED`",
            ]
        );
    }

    #[test]
    fn derive_replaces_previous_derived_diagnostics() {
        let missing = unique_missing_path();
        let text = format!("foo() {{\n  local UNUSED=1\n}}\nsource {missing}\n");
        let mut diagnostics = analyze(&text);
        assert_eq!(diagnostics.results().len(), 2);

        diagnostics.derive(&AnalysisResults::default());
        assert!(diagnostics.results().is_empty());
    }

    #[test]
    fn reset_clears_tree_diagnostics() {
        let text = "setopt bogus\n";
        let mut diagnostics = analyze(text);
        assert_eq!(diagnostics.results().len(), 1);

        diagnostics.reset();
        assert!(diagnostics.results().is_empty());
    }
}
