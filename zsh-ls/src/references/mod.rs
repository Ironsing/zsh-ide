//! Finds references to named items across zsh documents.
//!
//! [`GlobalReferenceAnalyzer`] extracts one document's declarations, references,
//! imports, and unresolved references. It also folds the document's
//! statically-known local variable table into `source` / `.` operands.
//! [`GlobalReferenceResolver`] combines those results across literal,
//! self-directory, and glob imports.
//!
//! Names live in two namespaces: commands (functions and aliases) and
//! variables. Clearly a function `foo` and a variable `foo` are different items.

mod global;
mod graph;
mod helpers;
mod local;
mod resolver;

pub use global::GlobalReferenceAnalyzer;
pub use local::LocalReferenceAnalyzer;
// Keeps the shared reference model reachable from the references module.
pub use graph::ImportGraph;
#[allow(unused_imports)]
pub use helpers::*;
pub use resolver::GlobalReferenceResolver;
