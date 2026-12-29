//! Reports unknown option flags passed to zsh builtins.

use std::collections::HashMap;
use std::sync::LazyLock;

use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity};
use tree_sitter::Node;

use crate::analysis::helpers::{arguments, command_name, node_range, node_text};
use crate::analysis::{DocumentContext, TreeAnalyzer};

use super::{DIAGNOSTIC_SOURCE, TreeDiagnosticAnalyzer};

/// How a builtin flag consumes its argument, following zsh's option parser.
#[derive(Debug, Clone, Copy)]
enum FlagArgument {
    None,
    Required,
    OptionalSameWord,
    OptionalNumeric,
}

/// Option parsing metadata for one zsh builtin.
#[derive(Debug)]
struct BuiltinSpec {
    flags: HashMap<char, FlagArgument>,
    plus_options: bool,
    handles_options: bool,
    skip_invalid_options: bool,
    print_options: bool,
}

/// All zsh builtin flag definitions, embedded from the generated builtin data.
static BUILTINS: LazyLock<HashMap<String, BuiltinSpec>> = LazyLock::new(|| {
    let data: serde_json::Value =
        serde_json::from_str(include_str!("../../data/zsh-builtins.json"))
            .expect("embedded zsh builtin data is valid JSON");
    let mut builtins = HashMap::new();
    for entry in data["builtins"]
        .as_array()
        .expect("embedded zsh builtin data has a builtin list")
    {
        let name = entry["name"]
            .as_str()
            .expect("embedded zsh builtin entry has a name");
        let mut flags = HashMap::new();
        for (flag, argument) in entry["flags"]
            .as_object()
            .expect("embedded zsh builtin entry has flags")
        {
            let mut characters = flag.chars();
            let flag = characters
                .next()
                .filter(|_| characters.next().is_none())
                .expect("embedded zsh builtin flag is one character");
            let argument = match argument
                .as_str()
                .expect("embedded zsh builtin flag has an argument kind")
            {
                "none" => FlagArgument::None,
                "required" => FlagArgument::Required,
                "optional_same_word" => FlagArgument::OptionalSameWord,
                "optional_numeric" => FlagArgument::OptionalNumeric,
                value => panic!("unknown zsh builtin flag argument kind `{value}`"),
            };
            flags.insert(flag, argument);
        }
        builtins.insert(
            name.to_string(),
            BuiltinSpec {
                flags,
                plus_options: entry["plus_options"]
                    .as_bool()
                    .expect("embedded zsh builtin entry has plus_options"),
                handles_options: entry["handles_options"]
                    .as_bool()
                    .expect("embedded zsh builtin entry has handles_options"),
                skip_invalid_options: entry["skip_invalid_options"]
                    .as_bool()
                    .expect("embedded zsh builtin entry has skip_invalid_options"),
                print_options: entry["print_options"]
                    .as_bool()
                    .expect("embedded zsh builtin entry has print_options"),
            },
        );
    }
    builtins
});

/// Collects the unknown-builtin-flag diagnostics of one document.
#[derive(Debug, Default)]
pub struct BuiltinDiagnosticsAnalyzer {
    diagnostics: Vec<Diagnostic>,
}

impl BuiltinDiagnosticsAnalyzer {
    /// Reports an unknown flag on `argument`.
    fn report_unknown(
        &mut self,
        builtin: &str,
        sign: char,
        flag: char,
        argument: Node<'_>,
        text: &str,
    ) {
        self.diagnostics.push(Diagnostic {
            range: node_range(argument, text),
            severity: Some(DiagnosticSeverity::WARNING),
            source: Some(DIAGNOSTIC_SOURCE.to_string()),
            message: format!("unknown flag `{sign}{flag}` for `{builtin}`"),
            ..Default::default()
        });
    }

    /// Validates flags when `name` is a builtin whose options are parsed by zsh.
    fn validate_builtin(&mut self, name: &str, arguments: &[Node<'_>], text: &str) {
        let Some(spec) = BUILTINS.get(name) else {
            return;
        };
        if spec.flags.is_empty() || spec.handles_options || spec.skip_invalid_options {
            return;
        }
        self.visit_arguments(name, arguments, text, spec);
    }

    /// Validates the leading option words of one builtin invocation.
    fn visit_arguments(
        &mut self,
        name: &str,
        arguments: &[Node<'_>],
        text: &str,
        spec: &BuiltinSpec,
    ) {
        let mut index = 0;
        while index < arguments.len() {
            let Some(word) = static_word(arguments[index], text) else {
                break;
            };
            let Some((sign, payload)) = option_parts(word, spec.plus_options) else {
                break;
            };
            if starts_with_digit(payload) {
                break;
            }

            let mut consumed_next = false;
            let mut saw_r = false;
            let mut saw_f = false;
            let mut flags = payload.char_indices().peekable();
            while let Some((_, flag)) = flags.next() {
                let Some(argument_kind) = spec.flags.get(&flag) else {
                    self.report_unknown(name, sign, flag, arguments[index], text);
                    continue;
                };
                if flag == 'R' {
                    saw_r = true;
                }
                if flag == 'f' {
                    saw_f = true;
                }
                match argument_kind {
                    FlagArgument::None => {}
                    FlagArgument::Required => {
                        if flags.peek().is_none() && index + 1 < arguments.len() {
                            consumed_next = true;
                        }
                        break;
                    }
                    FlagArgument::OptionalSameWord => {
                        if flags.peek().is_some() {
                            break;
                        }
                    }
                    FlagArgument::OptionalNumeric => {
                        if let Some((_, next)) = flags.peek().copied() {
                            if next.is_ascii_digit() {
                                break;
                            }
                        } else if arguments
                            .get(index + 1)
                            .map(|argument| node_text(*argument, text))
                            .is_some_and(starts_with_digit)
                        {
                            consumed_next = true;
                        }
                    }
                }
            }

            // After `print -R`, zsh switches to echo's limited option set with
            // invalid flags treated as operands, so later flags are not unknown.
            if spec.print_options && saw_r && !saw_f {
                break;
            }

            index += if consumed_next { 2 } else { 1 };
        }
    }

    /// Validates a command invocation when its command name is a zsh builtin.
    fn visit_command(&mut self, command: Node<'_>, text: &str) {
        let name = command_name(command, text);
        let args = arguments(command);
        if name == "builtin" {
            let Some((target, rest)) = args.split_first() else {
                return;
            };
            let Some(target) = static_word(*target, text) else {
                return;
            };
            self.validate_builtin(target, rest, text);
            return;
        }
        self.validate_builtin(name, &args, text);
    }

    /// Validates a declaration command such as `typeset` or `local`.
    fn visit_declaration(&mut self, declaration: Node<'_>, text: &str) {
        let Some(name) = declaration.child(0) else {
            return;
        };
        let name = node_text(name, text);
        let args = arguments(declaration);
        self.validate_builtin(name, &args, text);
    }
}

impl TreeDiagnosticAnalyzer for BuiltinDiagnosticsAnalyzer {
    fn results(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

impl TreeAnalyzer for BuiltinDiagnosticsAnalyzer {
    fn reset(&mut self) {
        self.diagnostics.clear();
    }

    fn visit(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        let text = context.text();
        match node.kind() {
            "command" => self.visit_command(node, text),
            "declaration_command" => self.visit_declaration(node, text),
            _ => {}
        }
    }

    fn leave(&mut self, _node: Node<'_>, _context: &DocumentContext<'_>) {}
}

/// Splits an option word into its sign and flag payload.
fn option_parts(word: &str, plus_options: bool) -> Option<(char, &str)> {
    if word == "-" || word == "--" || (plus_options && word == "+") {
        return None;
    }
    if let Some(rest) = word.strip_prefix("--") {
        return (!rest.is_empty()).then_some(('-', rest));
    }
    if let Some(rest) = word.strip_prefix('-') {
        return (!rest.is_empty()).then_some(('-', rest));
    }
    if plus_options {
        if let Some(rest) = word.strip_prefix('+') {
            return (!rest.is_empty()).then_some(('+', rest));
        }
    }
    None
}

/// The text of `node` when it is a static word.
fn static_word<'a>(node: Node<'_>, text: &'a str) -> Option<&'a str> {
    (node.kind() == "word").then(|| node_text(node, text))
}

/// Whether `word` begins with an ASCII digit.
fn starts_with_digit(word: &str) -> bool {
    word.chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit())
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

    fn analyze(analyzer: &mut BuiltinDiagnosticsAnalyzer, text: &str) {
        let tree = parse(text);
        let uri = "file:///tmp/a.zsh".parse().expect("valid uri");
        let context = DocumentContext::new(&uri, text);
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [analyzer]);
    }

    fn diagnostics(text: &str) -> Vec<Diagnostic> {
        let mut analyzer = BuiltinDiagnosticsAnalyzer::default();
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
    fn known_flags_and_combined_flags_produce_no_diagnostics() {
        let diagnostics = diagnostics(
            "print -rla -- foo\n\
             print -rC1 foo\n\
             print -u2 foo\n\
             read -r -k 3 -q VAR\n\
             typeset -gA arr\n\
             alias -L\n\
             typeset +r arr\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn unknown_print_flag_reports_range_and_message() {
        let diagnostics = diagnostics("print -q\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 6), (0, 8)));
        assert_eq!(diagnostics[0].message, "unknown flag `-q` for `print`");
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(diagnostics[0].source.as_deref(), Some("zsh-ls"));
    }

    #[test]
    fn combined_flags_report_the_unknown_flag() {
        let diagnostics = diagnostics("print -rq foo\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 6), (0, 9)));
        assert_eq!(diagnostics[0].message, "unknown flag `-q` for `print`");
    }

    #[test]
    fn unknown_flags_across_builtins_are_reported() {
        let diagnostics = diagnostics("read -x\ntypeset -Q\nalias -q\n");

        assert_eq!(
            messages(&diagnostics),
            [
                "unknown flag `-x` for `read`",
                "unknown flag `-Q` for `typeset`",
                "unknown flag `-q` for `alias`"
            ]
        );
        assert_eq!(diagnostics[0].range, range((0, 5), (0, 7)));
        assert_eq!(diagnostics[1].range, range((1, 8), (1, 10)));
        assert_eq!(diagnostics[2].range, range((2, 6), (2, 8)));
    }

    #[test]
    fn argument_flags_consume_their_arguments() {
        let diagnostics = diagnostics(
            "print -C -q\n\
             print -f -q\n\
             print -u 2 -q\n\
             read -d -q VAR\n",
        );

        assert_eq!(messages(&diagnostics), ["unknown flag `-q` for `print`"]);
        assert_eq!(diagnostics[0].range, range((2, 11), (2, 13)));
    }

    #[test]
    fn optional_numeric_arguments_consume_only_digits() {
        let diagnostics = diagnostics(
            "read -k -x VAR\n\
             read -k 3 -x VAR\n\
             read -k3 -x VAR\n",
        );

        assert_eq!(
            messages(&diagnostics),
            [
                "unknown flag `-x` for `read`",
                "unknown flag `-x` for `read`",
                "unknown flag `-x` for `read`"
            ]
        );
    }

    #[test]
    fn plus_options_are_supported_for_relevant_builtins() {
        let diagnostics = diagnostics(
            "typeset +Q arr\n\
             alias +q\n\
             print +q foo\n",
        );

        assert_eq!(
            messages(&diagnostics),
            [
                "unknown flag `+Q` for `typeset`",
                "unknown flag `+q` for `alias`"
            ]
        );
    }

    #[test]
    fn skip_invalid_and_optionless_builtins_do_not_report() {
        let diagnostics = diagnostics(
            "echo -q\n\
             cd -z\n\
             printf -q\n\
             true -x\n\
             set -e\n\
             sort -V\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn flags_after_operands_and_double_dash_are_not_checked() {
        let diagnostics = diagnostics(
            "print foo -q\n\
             print -- -q\n\
             print - foo\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn print_r_stops_flag_checking_but_print_rf_does_not() {
        let diagnostics = diagnostics("print -R -q\nprint -Rf format -q\n");

        assert_eq!(messages(&diagnostics), ["unknown flag `-q` for `print`"]);
    }

    #[test]
    fn dynamic_arguments_stop_flag_checking() {
        let diagnostics = diagnostics(
            "print $flag -q\n\
             print \"$flag\" -q\n",
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn builtin_precommand_validates_the_target_builtin() {
        let diagnostics = diagnostics("builtin print -q\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, range((0, 14), (0, 16)));
        assert_eq!(diagnostics[0].message, "unknown flag `-q` for `print`");
    }

    #[test]
    fn reset_clears_previous_results() {
        let mut analyzer = BuiltinDiagnosticsAnalyzer::default();

        analyze(&mut analyzer, "print -q\n");
        assert_eq!(analyzer.results().len(), 1);

        analyze(&mut analyzer, "print -r foo\n");
        assert!(analyzer.results().is_empty());
    }
}
