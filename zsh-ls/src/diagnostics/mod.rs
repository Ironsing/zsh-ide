//! Surfaces syntax and parse errors found in a parsed zsh document.

use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, Range};
use tree_sitter::Node;

use crate::analysis::helpers::{node_range, node_text, position};
use crate::analysis::{Analyzer, DocumentContext};

/// The source attached to syntax diagnostics.
const DIAGNOSTIC_SOURCE: &str = "zsh-ls";

/// Message used when an error node does not look like a single token.
const GENERIC_MESSAGE: &str = "syntax error";

/// The longest token reported by name in a diagnostic message.
const MAX_TOKEN_LENGTH: usize = 32;

/// One active `ERROR` node during the tree traversal.
#[derive(Debug, Default)]
struct ErrorFrame {
    /// Whether a nested `ERROR` has been seen below this node.
    has_nested_error: bool,
}

/// Collects the syntax diagnostics of one document.
#[derive(Debug, Default)]
pub struct SyntaxDiagnosticsAnalyzer {
    diagnostics: Vec<Diagnostic>,
    error_frames: Vec<ErrorFrame>,
}

impl SyntaxDiagnosticsAnalyzer {
    /// The syntax diagnostics found, in document order.
    pub fn results(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Emits a diagnostic for `node` unless it is an outer `ERROR` wrapping a
    /// nested `ERROR`, in which case the nested node is the innermost one.
    fn leave_error(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        let Some(frame) = self.error_frames.pop() else {
            return;
        };
        if frame.has_nested_error {
            return;
        }

        let text = context.text();
        self.diagnostics.push(Diagnostic {
            range: node_range(node, text),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some(DIAGNOSTIC_SOURCE.to_string()),
            message: error_message(node, text),
            ..Default::default()
        });
    }

    /// Emits a zero-width diagnostic at the insertion point of `node`.
    fn leave_missing(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        let start = position(node.start_byte(), context.text());
        self.diagnostics.push(Diagnostic {
            range: Range { start, end: start },
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some(DIAGNOSTIC_SOURCE.to_string()),
            message: missing_message(node),
            ..Default::default()
        });
    }
}

impl Analyzer for SyntaxDiagnosticsAnalyzer {
    fn reset(&mut self) {
        self.diagnostics.clear();
        self.error_frames.clear();
    }

    fn visit(&mut self, node: Node<'_>, _context: &DocumentContext<'_>) {
        if !node.is_error() {
            return;
        }

        if let Some(parent) = self.error_frames.last_mut() {
            parent.has_nested_error = true;
        }
        self.error_frames.push(ErrorFrame::default());
    }

    fn leave(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        if node.is_missing() {
            self.leave_missing(node, context);
        } else if node.is_error() {
            self.leave_error(node, context);
        }
    }
}

/// The message for an innermost `ERROR` node.
fn error_message(node: Node<'_>, text: &str) -> String {
    token_text(node, text).map_or_else(
        || GENERIC_MESSAGE.to_string(),
        |token| format!("unexpected `{token}`"),
    )
}

/// The message for a `MISSING` node.
fn missing_message(node: Node<'_>) -> String {
    format!("missing `{}`", node.kind())
}

/// The source text of `node` when it looks like a single anonymous token.
fn token_text<'a>(node: Node<'_>, text: &'a str) -> Option<&'a str> {
    if node.named_child_count() > 0 {
        return None;
    }

    let token = node_text(node, text).trim();
    if token.is_empty()
        || token.chars().any(char::is_whitespace)
        || token.chars().count() > MAX_TOKEN_LENGTH
    {
        return None;
    }

    Some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::{Position, Range};
    use tree_sitter::{Parser, Tree};

    fn parse(text: &str) -> Tree {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_zsh::LANGUAGE.into())
            .expect("zsh grammar is valid");
        parser.parse(text, None).expect("tree is produced")
    }

    fn analyze(analyzer: &mut SyntaxDiagnosticsAnalyzer, text: &str) {
        let tree = parse(text);
        let uri = "file:///tmp/a.zsh".parse().expect("valid uri");
        let context = DocumentContext::new(&uri, text);
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [analyzer]);
    }

    fn diagnostics(text: &str) -> Vec<Diagnostic> {
        let mut analyzer = SyntaxDiagnosticsAnalyzer::default();
        analyze(&mut analyzer, text);
        analyzer.results().to_vec()
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> Range {
        Range {
            start: Position::new(start.0, start.1),
            end: Position::new(end.0, end.1),
        }
    }

    #[test]
    fn single_token_error_names_the_token() {
        let diagnostics = diagnostics("echo )\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 5), (0, 6)));
        assert_eq!(diagnostics[0].message, "unexpected `)`");
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diagnostics[0].source.as_deref(), Some("zsh-ls"));
    }

    #[test]
    fn keyword_token_error_names_the_token() {
        let diagnostics = diagnostics("for x in; do echo $x done\n");

        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].range, range((0, 6), (0, 8)));
        assert_eq!(diagnostics[0].message, "unexpected `in`");
        assert_eq!(diagnostics[1].range, range((1, 0), (1, 0)));
        assert_eq!(diagnostics[1].message, "missing `done`");
    }

    #[test]
    fn nested_error_is_reported_without_the_outer_error() {
        let diagnostics = diagnostics("echo foo ) bar\necho ok\nif then\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 9), (0, 10)));
        assert_eq!(diagnostics[0].message, "unexpected `)`");
    }

    #[test]
    fn structured_error_uses_the_generic_message() {
        let diagnostics = diagnostics("if true; echo hi; fi\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 0), (1, 0)));
        assert_eq!(diagnostics[0].message, "syntax error");
    }

    #[test]
    fn multiple_anonymous_children_use_the_generic_message() {
        let diagnostics = diagnostics("echo ) )\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 5), (0, 8)));
        assert_eq!(diagnostics[0].message, "syntax error");
    }

    #[test]
    fn missing_node_produces_a_zero_width_diagnostic() {
        let diagnostics = diagnostics("if true; then\n  echo hi\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((2, 0), (2, 0)));
        assert_eq!(diagnostics[0].message, "missing `fi`");
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diagnostics[0].source.as_deref(), Some("zsh-ls"));
    }

    #[test]
    fn reset_clears_previous_results() {
        let mut analyzer = SyntaxDiagnosticsAnalyzer::default();

        analyze(&mut analyzer, "echo )\n");
        assert_eq!(analyzer.results().len(), 1);

        analyze(&mut analyzer, "echo ok\n");
        assert!(analyzer.results().is_empty());
    }
}
