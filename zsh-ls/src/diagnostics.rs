//! Surfaces diagnostics found in a parsed zsh document.

mod options;
mod source;
mod syntax;
mod unused;

pub(crate) use options::OptionDiagnosticsAnalyzer;
pub(crate) use source::SourceDiagnosticsAnalyzer;
pub(crate) use syntax::SyntaxDiagnosticsAnalyzer;
pub(crate) use unused::UnusedLocalDiagnosticsAnalyzer;

/// The source attached to diagnostics.
const DIAGNOSTIC_SOURCE: &str = "zsh-ls";
