//! Surfaces diagnostics found in a parsed zsh document.

mod options;
mod syntax;

pub(crate) use options::OptionDiagnosticsAnalyzer;
pub(crate) use syntax::SyntaxDiagnosticsAnalyzer;

/// The source attached to diagnostics.
const DIAGNOSTIC_SOURCE: &str = "zsh-ls";
