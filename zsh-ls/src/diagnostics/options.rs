//! Reports unknown zsh options.

use std::collections::HashSet;
use std::sync::LazyLock;

use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity};
use tree_sitter::Node;

use crate::analysis::helpers::{arguments, command_name, node_range, node_text};
use crate::analysis::{DocumentContext, TreeAnalyzer};

use super::{DIAGNOSTIC_SOURCE, TreeDiagnosticAnalyzer};

/// All zsh option and option-alias names, embedded from the generated option data.
static VALID_OPTION_NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let data: serde_json::Value = serde_json::from_str(include_str!("../../data/zsh-options.json"))
        .expect("embedded zsh option data is valid JSON");
    let mut names = HashSet::new();
    for section in ["options", "aliases"] {
        for entry in data[section]
            .as_array()
            .expect("embedded zsh option data has option lists")
        {
            let name = entry["name"]
                .as_str()
                .expect("embedded zsh option entry has a name");
            names.insert(normalize_option_name(name));
        }
    }
    names
});

/// Collects the unknown-option diagnostics of one document.
#[derive(Debug, Default)]
pub struct OptionDiagnosticsAnalyzer {
    diagnostics: Vec<Diagnostic>,
}

impl OptionDiagnosticsAnalyzer {
    /// Reports `node` when it is a static option name that zsh does not know.
    fn report_if_unknown(&mut self, node: Node<'_>, text: &str) {
        let Some(name) = static_word(node, text) else {
            return;
        };
        if name.is_empty() || is_flag_like(name) || is_known_option(name) {
            return;
        }

        self.diagnostics.push(Diagnostic {
            range: node_range(node, text),
            severity: Some(DiagnosticSeverity::WARNING),
            source: Some(DIAGNOSTIC_SOURCE.to_string()),
            message: format!("unknown option `{name}`"),
            ..Default::default()
        });
    }

    /// Validates the option names passed to `setopt` or `unsetopt`.
    fn visit_setopt(&mut self, command: Node<'_>, text: &str) {
        let mut match_patterns = false;
        for argument in arguments(command) {
            let Some(raw) = static_word(argument, text) else {
                continue;
            };
            if raw == "-m" {
                match_patterns = true;
                continue;
            }
            if raw == "--" || is_flag_like(raw) || match_patterns {
                continue;
            }
            self.report_if_unknown(argument, text);
        }
    }

    /// Validates the option names following `-o` or `+o` in `set`.
    fn visit_set(&mut self, command: Node<'_>, text: &str) {
        let arguments = arguments(command);
        let mut index = 0;
        while index + 1 < arguments.len() {
            let argument = arguments[index];
            if matches!(static_word(argument, text), Some("-o") | Some("+o")) {
                self.report_if_unknown(arguments[index + 1], text);
                index += 2;
            } else {
                index += 1;
            }
        }
    }

    /// Validates the index of `$options[...]` or `${options[...]}`.
    fn visit_option_access(&mut self, node: Node<'_>, text: &str) {
        if !references_options_variable(node, text) {
            return;
        }
        let Some(index) = node.child_by_field_name("index") else {
            return;
        };
        self.report_if_unknown(index, text);
    }

    /// Validates the index of an `options[...]` subscript.
    fn visit_subscript(&mut self, node: Node<'_>, text: &str) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        if name.kind() != "variable_name" || node_text(name, text) != "options" {
            return;
        }
        let Some(index) = node.child_by_field_name("index") else {
            return;
        };
        self.report_if_unknown(index, text);
    }
}

impl TreeDiagnosticAnalyzer for OptionDiagnosticsAnalyzer {
    fn results(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

impl TreeAnalyzer for OptionDiagnosticsAnalyzer {
    fn reset(&mut self) {
        self.diagnostics.clear();
    }

    fn visit(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        let text = context.text();
        match node.kind() {
            "command" => match command_name(node, text) {
                "setopt" | "unsetopt" => self.visit_setopt(node, text),
                "set" => self.visit_set(node, text),
                _ => {}
            },
            "variable_ref" | "expansion" => self.visit_option_access(node, text),
            "subscript" => self.visit_subscript(node, text),
            _ => {}
        }
    }

    fn leave(&mut self, _node: Node<'_>, _context: &DocumentContext<'_>) {}
}

/// Normalizes an option name the way zsh's `optlookup` does.
fn normalize_option_name(name: &str) -> String {
    name.chars()
        .filter(|&character| character != '_')
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// Whether `name` is a known option or option alias.
fn is_known_option(name: &str) -> bool {
    let normalized = normalize_option_name(name);
    if let Some(without_no) = normalized.strip_prefix("no") {
        if !without_no.is_empty() && VALID_OPTION_NAMES.contains(without_no) {
            return true;
        }
    }
    VALID_OPTION_NAMES.contains(&normalized)
}

/// The text of `node` when it is a static word.
fn static_word<'a>(node: Node<'_>, text: &'a str) -> Option<&'a str> {
    (node.kind() == "word").then(|| node_text(node, text))
}

/// Whether `word` is an option-like flag rather than an option name.
fn is_flag_like(word: &str) -> bool {
    word.starts_with('-') || word.starts_with('+')
}

/// Whether `node` is a direct variable reference to the special `options` parameter.
fn references_options_variable(node: Node<'_>, text: &str) -> bool {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .any(|child| child.kind() == "simple_variable_name" && node_text(child, text) == "options")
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

    fn analyze(analyzer: &mut OptionDiagnosticsAnalyzer, text: &str) {
        let tree = parse(text);
        let uri = "file:///tmp/a.zsh".parse().expect("valid uri");
        let context = DocumentContext::new(&uri, text);
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [analyzer]);
    }

    fn diagnostics(text: &str) -> Vec<Diagnostic> {
        let mut analyzer = OptionDiagnosticsAnalyzer::default();
        analyze(&mut analyzer, text);
        analyzer.results().to_vec()
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> Range {
        Range {
            start: Position::new(start.0, start.1),
            end: Position::new(end.0, end.1),
        }
    }

    fn messages(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect()
    }

    #[test]
    fn known_options_and_aliases_produce_no_diagnostics() {
        let diagnostics = diagnostics(
            "setopt aliases dotglob GLOB_DOTS\n\
             unsetopt no_beep\n\
             set -o noclobber -o globdots\n\
             set +o no_clobber\n\
             echo $options[correct] ${options[(I)correct]}\n\
             options[correct]=on\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn option_names_are_normalized_like_zsh() {
        let diagnostics = diagnostics(
            "setopt nomatch nonomatch\n\
             unsetopt NO_BEEP\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn unknown_setopt_name_reports_the_option_range() {
        let diagnostics = diagnostics("setopt bogus\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 7), (0, 12)));
        assert_eq!(diagnostics[0].message, "unknown option `bogus`");
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(diagnostics[0].source.as_deref(), Some("zsh-ls"));
    }

    #[test]
    fn multiple_unknown_names_each_get_a_diagnostic() {
        let diagnostics = diagnostics("setopt aliases bogus also_bad\n");

        assert_eq!(
            messages(&diagnostics),
            ["unknown option `bogus`", "unknown option `also_bad`"]
        );
    }

    #[test]
    fn unknown_names_in_all_command_forms_are_reported() {
        let diagnostics = diagnostics("unsetopt bad_name\nset -o nope\nset +o wrong\n");

        assert_eq!(
            messages(&diagnostics),
            [
                "unknown option `bad_name`",
                "unknown option `nope`",
                "unknown option `wrong`"
            ]
        );
    }

    #[test]
    fn set_option_range_spans_only_the_option_name() {
        let diagnostics = diagnostics("set -o nope\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 7), (0, 11)));
    }

    #[test]
    fn unknown_names_in_option_accesses_are_reported() {
        let diagnostics = diagnostics(
            "echo $options[bogus]\n\
             print ${options[nope]}\n\
             options[bad]=on\n\
             $options[wrong]=on\n",
        );

        assert_eq!(
            messages(&diagnostics),
            [
                "unknown option `bogus`",
                "unknown option `nope`",
                "unknown option `bad`",
                "unknown option `wrong`"
            ]
        );
        assert_eq!(diagnostics[0].range, range((0, 14), (0, 19)));
        assert_eq!(diagnostics[1].range, range((1, 16), (1, 20)));
        assert_eq!(diagnostics[2].range, range((2, 8), (2, 11)));
        assert_eq!(diagnostics[3].range, range((3, 9), (3, 14)));
    }

    #[test]
    fn dynamic_and_pattern_forms_are_skipped() {
        let diagnostics = diagnostics(
            "setopt $option\n\
             setopt -m 'foo*'\n\
             set -o\n\
             echo $options[$name]\n\
             echo $options[foo*]\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn reset_clears_previous_results() {
        let mut analyzer = OptionDiagnosticsAnalyzer::default();

        analyze(&mut analyzer, "setopt bogus\n");
        assert_eq!(analyzer.results().len(), 1);

        analyze(&mut analyzer, "setopt aliases\n");
        assert!(analyzer.results().is_empty());
    }
}
