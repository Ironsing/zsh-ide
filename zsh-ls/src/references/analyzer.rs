//! Per-document reference extraction and local variable folding.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::PathBuf;

use tower_lsp_server::ls_types::Uri;
use tree_sitter::Node;

use crate::analysis::Analyzer;
use crate::syntax::{arguments, node_text, operands};

use super::common::{
    Declaration, Extent, GlobImport, Import, ItemReferences, Namespace, Reference,
    ReferenceResults, UnresolvedReference, literal_path, self_directory_path, strip_zsh_qualifier,
};

/// The command name that defines shell aliases.
const ALIAS_COMMAND: &str = "alias";

/// Command names that pull another file into the current shell.
const SOURCE_COMMANDS: &[&str] = &["source", "."];

/// A declaration collected during the tree-traversal, before its URI is known.
#[derive(Debug)]
struct PendingDeclaration {
    namespace: Namespace,
    name: String,
    name_extent: Extent,
    body: Extent,
}

/// A non-declaration occurrence collected during the tree-traversal.
#[derive(Debug)]
struct PendingReference {
    namespace: Namespace,
    name: String,
    extent: Extent,
}

/// One operand of a `source` command collected during the tree-traversal.
#[derive(Debug)]
struct PendingImportPath {
    raw: String,
    /// Whether statically-known variables may be substituted into this operand.
    foldable: bool,
}

/// A `source` command collected during the tree-traversal, before its URI is
/// known.
#[derive(Debug)]
struct PendingImport {
    paths: Vec<PendingImportPath>,
}

/// A glob collected during the tree-traversal, before its URI is known.
#[derive(Debug)]
enum PendingGlobImport {
    /// A static glob extracted at visit time.
    Static(String),
    /// A raw expression that may become a static glob after variable folding.
    Dynamic { raw: String, foldable: bool },
}

/// The assignments to one variable in a document, collected for the local
/// variable table built at [`ReferenceAnalyzer::finish`].
#[derive(Debug, Default)]
struct PendingVariableAssignment {
    /// How many times the name is assigned anywhere in the document.
    count: usize,
    /// The raw right-hand side when this is the only top-level scalar
    /// assignment, before checking whether the value is foldable.
    candidate: Option<String>,
}

/// Collects the references of one document for the resolver to consume.
///
/// Call [`Self::finish`] with the document's URI after the walk to build
/// [`Self::references`], [`Self::imports`], [`Self::glob_imports`], and
/// [`Self::unresolved`].
#[derive(Debug, Default)]
pub struct ReferenceAnalyzer {
    declarations: Vec<PendingDeclaration>,
    occurrences: Vec<PendingReference>,
    declared: HashSet<(Namespace, String)>,
    /// Active function scopes, outwards-in, holding locals declared so far.
    scopes: Vec<HashSet<String>>,
    pending_imports: Vec<PendingImport>,
    pending_glob_imports: Vec<PendingGlobImport>,
    variable_assignments: HashMap<String, PendingVariableAssignment>,
    references: Vec<ItemReferences>,
    imports: Vec<Import>,
    glob_imports: Vec<GlobImport>,
    unresolved: Vec<UnresolvedReference>,
}

impl ReferenceAnalyzer {
    /// The references found, one entry per declared item, in declaration
    /// order. Only valid after [`Self::finish`].
    pub fn references(&self) -> &[ItemReferences] {
        &self.references
    }

    /// The `source` / `.` commands found, in document order. Only valid after
    /// [`Self::finish`].
    pub fn imports(&self) -> &[Import] {
        &self.imports
    }

    /// The globs sourced through loops or direct `source` / `.` commands, in
    /// document order. Only valid after [`Self::finish`].
    pub fn glob_imports(&self) -> &[GlobImport] {
        &self.glob_imports
    }

    /// The references whose names have no declaration in this document, in
    /// occurrence order. Only valid after [`Self::finish`].
    pub fn unresolved(&self) -> &[UnresolvedReference] {
        &self.unresolved
    }

    /// A borrowed view of the finished document-local results.
    pub fn results(&self) -> ReferenceResults<'_> {
        ReferenceResults {
            items: self.references(),
            imports: self.imports(),
            glob_imports: self.glob_imports(),
            unresolved: self.unresolved(),
        }
    }

    /// Builds the final document-local results for the document at `uri`.
    pub fn finish(&mut self, uri: &Uri) {
        self.references.clear();
        self.imports.clear();
        self.glob_imports.clear();
        self.unresolved.clear();

        self.finish_references(uri);
        self.finish_unresolved(uri);
        let variables = self.local_variable_table(uri);
        self.finish_imports(uri, &variables);
        self.finish_glob_imports(uri, &variables);
    }

    /// Builds the declared-item references.
    fn finish_references(&mut self, uri: &Uri) {
        for declaration in &self.declarations {
            let refs = self
                .occurrences
                .iter()
                .filter(|occurrence| {
                    occurrence.namespace == declaration.namespace
                        && occurrence.name == declaration.name
                })
                .map(|occurrence| Reference {
                    uri: uri.clone(),
                    extent: occurrence.extent,
                })
                .collect();
            self.references.push(ItemReferences {
                namespace: declaration.namespace,
                name: declaration.name.clone(),
                declaration: Declaration {
                    uri: uri.clone(),
                    name: declaration.name_extent,
                    body: declaration.body,
                },
                refs,
            });
        }
    }

    /// Collects occurrences that have no declaration in this document.
    fn finish_unresolved(&mut self, uri: &Uri) {
        for occurrence in &self.occurrences {
            if self
                .declared
                .contains(&(occurrence.namespace, occurrence.name.clone()))
            {
                continue;
            }
            self.unresolved.push(UnresolvedReference {
                namespace: occurrence.namespace,
                name: occurrence.name.clone(),
                reference: Reference {
                    uri: uri.clone(),
                    extent: occurrence.extent,
                },
            });
        }
    }

    /// Folds known variables into the pending `source` / `.` imports.
    fn finish_imports(&mut self, uri: &Uri, variables: &HashMap<String, String>) {
        for pending in &self.pending_imports {
            let paths = pending
                .paths
                .iter()
                .map(|pending_path| {
                    if pending_path.foldable {
                        fold_source_operand(&pending_path.raw, variables)
                            .map(|folded| folded.path)
                            .unwrap_or_else(|| pending_path.raw.clone())
                    } else {
                        pending_path.raw.clone()
                    }
                })
                .collect();
            self.imports.push(Import {
                uri: uri.clone(),
                paths,
            });
        }
    }

    /// Folds known variables into the pending glob imports.
    fn finish_glob_imports(&mut self, uri: &Uri, variables: &HashMap<String, String>) {
        for pending in &self.pending_glob_imports {
            let glob = match pending {
                PendingGlobImport::Static(glob) => Some(glob.clone()),
                PendingGlobImport::Dynamic { raw, foldable } => foldable
                    .then(|| fold_source_operand(raw, variables))
                    .flatten()
                    .and_then(|folded| folded.glob),
            };
            if let Some(glob) = glob {
                self.glob_imports.push(GlobImport {
                    uri: uri.clone(),
                    glob,
                });
            }
        }
    }

    /// The statically-known scalar assignments in this document.
    ///
    /// A name is usable only when it is assigned exactly once in the document,
    /// there is a top-level scalar candidate for it, and its value folds to a
    /// path using only literals, `~`, `$HOME`, or a self-directory expression.
    fn local_variable_table(&self, uri: &Uri) -> HashMap<String, String> {
        let mut table = HashMap::new();
        for (name, pending) in &self.variable_assignments {
            if pending.count != 1 {
                continue;
            }
            let Some(raw) = &pending.candidate else {
                continue;
            };
            if let Some(value) = fold_variable_value(uri, raw) {
                table.insert(name.clone(), value);
            }
        }
        table
    }

    /// Records a declaration; a second declaration of the same item counts as a
    /// reference to the first.
    fn declare(&mut self, namespace: Namespace, name: &str, name_extent: Extent, body: Extent) {
        if !self.declared.insert((namespace, name.to_string())) {
            self.refer(namespace, name, name_extent);
            return;
        }
        self.declarations.push(PendingDeclaration {
            namespace,
            name: name.to_string(),
            name_extent,
            body,
        });
    }

    /// Records an occurrence of a name, unless it resolves to an active local.
    fn refer(&mut self, namespace: Namespace, name: &str, extent: Extent) {
        if self.resolves_locally(namespace, name) {
            return;
        }
        self.occurrences.push(PendingReference {
            namespace,
            name: name.to_string(),
            extent,
        });
    }

    /// Whether `name` is visible as a local variable in an active function
    /// scope.
    fn resolves_locally(&self, namespace: Namespace, name: &str) -> bool {
        namespace == Namespace::Variable
            && self.scopes.iter().rev().any(|locals| locals.contains(name))
    }

    /// Adds names declared by a declaration command to the active function
    /// scope. The names become visible only after the command's children have
    /// been visited, so a right-hand side resolves before the new locals.
    fn leave_declaration(&mut self, node: Node<'_>, text: &str) {
        let Some(scope) = self.scopes.last_mut() else {
            return;
        };
        if declaration_is_global(node, text) {
            return;
        }
        for name in declaration_variable_names(node, text) {
            scope.insert(name);
        }
    }

    /// A `function_definition` declares its `name` when it has one; anonymous
    /// functions declare nothing.
    fn visit_function(&mut self, node: Node<'_>, text: &str) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let name_text = node_text(name, text);
        if name_text.is_empty() {
            return;
        }
        self.declare(
            Namespace::Command,
            name_text,
            Extent::from_node(name, text),
            Extent::from_node(node, text),
        );
    }

    /// An `alias` command declares the name before each `=` in its operands;
    /// a `source` / `.` command records its path operands; every other command
    /// calls a command by its literal name.
    fn visit_command(&mut self, command: Node<'_>, text: &str) {
        let Some(name_node) = command.child_by_field_name("name") else {
            return;
        };
        let Some(word) = literal_word(name_node) else {
            return;
        };
        let name = node_text(word, text);

        if SOURCE_COMMANDS.contains(&name) {
            self.visit_source(command, text);
        }
        if name == ALIAS_COMMAND {
            self.visit_alias(command, text);
            return;
        }
        if !name.is_empty() {
            self.refer(Namespace::Command, name, Extent::from_node(word, text));
        }
    }

    /// A `source` / `.` command contributes one import, carrying all its path
    /// operands whether literal or dynamic. Statically-known glob operands
    /// also contribute a [`GlobImport`].
    fn visit_source(&mut self, command: Node<'_>, text: &str) {
        let arguments = operands(command, text);
        let loop_variables = enclosing_loop_variables(command, text);
        let mut paths = Vec::with_capacity(arguments.len());

        for operand in arguments {
            let raw = node_text(operand, text);
            let foldable = is_foldable_operand(raw, &loop_variables);
            self.record_glob_import(operand, raw, foldable, text);
            paths.push(PendingImportPath {
                raw: raw.to_string(),
                foldable,
            });
        }
        self.pending_imports.push(PendingImport { paths });
    }

    /// Records a static glob, or a foldable dynamic glob, for one candidate node.
    fn record_glob_import(&mut self, node: Node<'_>, raw: &str, foldable: bool, text: &str) {
        if let Some(glob) = static_glob(node, text) {
            self.pending_glob_imports
                .push(PendingGlobImport::Static(glob));
        } else if foldable && raw.contains('$') {
            self.pending_glob_imports.push(PendingGlobImport::Dynamic {
                raw: raw.to_string(),
                foldable,
            });
        }
    }

    /// A `for` loop over static globs whose body sources its loop variable
    /// contributes one [`GlobImport`] per glob value.
    fn visit_for(&mut self, node: Node<'_>, text: &str) {
        let Some(variable_node) = node.child_by_field_name("variable") else {
            return;
        };
        let variable = node_text(variable_node, text);
        if variable.is_empty() {
            return;
        }
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        if !body_sources_variable(body, variable, text) {
            return;
        }

        let mut cursor = node.walk();
        for value in node.children_by_field_name("value", &mut cursor) {
            let raw = node_text(value, text);
            let loop_variables = enclosing_loop_variables(value, text);
            let foldable = is_foldable_operand(raw, &loop_variables);
            self.record_glob_import(value, raw, foldable, text);
        }
    }

    /// An `alias` command declares one name per `name=value` operand.
    fn visit_alias(&mut self, command: Node<'_>, text: &str) {
        let body = Extent::from_node(command, text);
        for operand in operands(command, text) {
            let Some(word) = alias_name_word(operand) else {
                continue;
            };
            let word_text = node_text(word, text);
            let Some((name, _)) = word_text.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            self.declare(
                Namespace::Command,
                name,
                Extent::prefix(word, name.len(), text),
                body,
            );
        }
    }

    /// A top-level `variable_assignment` declares (or later assigns) its base name.
    fn visit_assignment(&mut self, node: Node<'_>, text: &str) {
        let Some(name_node) = assignment_name(node) else {
            return;
        };
        let name = node_text(name_node, text);
        if name.is_empty() {
            return;
        }

        let top_level = is_top_level(node);
        let pending = self
            .variable_assignments
            .entry(name.to_string())
            .or_default();
        pending.count += 1;
        if pending.count == 1 && top_level {
            let scalar = node
                .child_by_field_name("name")
                .is_some_and(|field| field.kind() != "subscript");
            if scalar {
                pending.candidate = assignment_value(node, text).map(ToOwned::to_owned);
            }
        }

        if !top_level {
            return;
        }
        self.declare(
            Namespace::Variable,
            name,
            Extent::from_node(name_node, text),
            Extent::from_node(node, text),
        );
    }

    /// A `simple_variable_name` is a variable reference wherever it appears
    /// (`$FOO`, `${FOO}`, `${(k)FOO}`, …).
    fn visit_variable_name(&mut self, node: Node<'_>, text: &str) {
        let name = node_text(node, text);
        if name.is_empty() {
            return;
        }
        self.refer(Namespace::Variable, name, Extent::from_node(node, text));
    }
}

/// A statically-folded path expression.
#[derive(Debug)]
struct FoldedPath {
    path: String,
    glob: Option<String>,
}

/// Substitutes known variables in a `source` / `.` operand.
fn fold_source_operand(raw: &str, variables: &HashMap<String, String>) -> Option<FoldedPath> {
    if !raw.contains('$') {
        return None;
    }
    fold_variables(raw, variables)
}

/// Folds a variable assignment's right-hand side into a usable path string.
fn fold_variable_value(source: &Uri, raw: &str) -> Option<String> {
    if let Some(path) = self_directory_path(source, raw) {
        return valid_variable_value(path.to_string_lossy().into_owned());
    }
    if raw.contains('$') {
        let folded = fold_variables(raw, &HashMap::new())?;
        return valid_variable_value(folded.path);
    }
    let path = literal_path(raw)?;
    valid_variable_value(path.to_string_lossy().into_owned())
}

/// Rejects assignment values that would not be a plain, single path.
fn valid_variable_value(value: String) -> Option<String> {
    if value.is_empty()
        || value == "~"
        || value.starts_with("~/")
        || value.chars().any(|ch| {
            matches!(
                ch,
                '$' | '`'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '('
                    | ')'
                    | '|'
                    | '<'
                    | '>'
                    | ';'
                    | '&'
                    | '\n'
            )
        })
    {
        return None;
    }
    Some(value)
}

/// Substitutes `$VAR`, `${VAR}`, and `${VAR:-…}` in `raw` from `variables`.
///
/// `${VAR:-default}` uses `VAR` only when it is known; the default is never
/// used. Other parameter modifiers and unknown variables refuse the fold.
fn fold_variables(raw: &str, variables: &HashMap<String, String>) -> Option<FoldedPath> {
    let chars: Vec<char> = raw.chars().collect();
    let mut path = String::new();
    let mut index = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut expanded = false;
    let mut has_glob = false;

    while index < chars.len() {
        let ch = chars[index];
        if escaped {
            path.push(ch);
            escaped = false;
            index += 1;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            index += 1;
            continue;
        }
        if quote.is_some_and(|open| open == ch) {
            quote = None;
            index += 1;
            continue;
        }
        if quote.is_none() && (ch == '\'' || ch == '"') {
            quote = Some(ch);
            index += 1;
            continue;
        }
        if ch == '$' && quote != Some('\'') {
            index = append_expansion(&chars, index, variables, &mut path)?;
            expanded = true;
            continue;
        }
        if quote.is_none() && matches!(ch, '*' | '?' | '[' | '{') {
            has_glob = true;
        }
        path.push(ch);
        index += 1;
    }

    if escaped || quote.is_some() || !expanded {
        return None;
    }
    let glob = has_glob.then(|| strip_zsh_qualifier(&path).to_string());
    Some(FoldedPath { path, glob })
}

/// Appends the `$…` expansion at `index`, returning the next index.
fn append_expansion(
    chars: &[char],
    index: usize,
    variables: &HashMap<String, String>,
    path: &mut String,
) -> Option<usize> {
    let (value, next) = expand_variable(chars, index, variables)?;
    path.push_str(&value);
    Some(next)
}

/// Expands one `$…` expansion starting at `index`.
fn expand_variable(
    chars: &[char],
    index: usize,
    variables: &HashMap<String, String>,
) -> Option<(String, usize)> {
    let next = index + 1;
    let first = *chars.get(next)?;
    if first == '{' {
        expand_braced_variable(chars, next, variables)
    } else {
        expand_simple_variable(chars, next, variables)
    }
}

/// Expands a `${…}` expansion whose `{` is at `open`.
fn expand_braced_variable(
    chars: &[char],
    open: usize,
    variables: &HashMap<String, String>,
) -> Option<(String, usize)> {
    let mut depth = 1usize;
    let mut cursor = open + 1;
    let start = cursor;
    while cursor < chars.len() {
        match chars[cursor] {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    if depth != 0 {
        return None;
    }

    let content: String = chars[start..cursor].iter().collect();
    let name_length = identifier_prefix_len(&content);
    if name_length == 0 {
        return None;
    }
    let name = &content[..name_length];
    let rest = &content[name_length..];
    if rest.is_empty() || rest.starts_with(":-") {
        let value = lookup_variable(name, variables)?;
        return Some((value, cursor + 1));
    }
    None
}

/// Expands a `$NAME` expansion whose name starts at `start`.
fn expand_simple_variable(
    chars: &[char],
    start: usize,
    variables: &HashMap<String, String>,
) -> Option<(String, usize)> {
    if !is_variable_start(*chars.get(start)?) {
        return None;
    }
    let mut cursor = start + 1;
    while cursor < chars.len() && is_variable_continue(chars[cursor]) {
        cursor += 1;
    }
    let name: String = chars[start..cursor].iter().collect();
    let value = lookup_variable(&name, variables)?;
    Some((value, cursor))
}

/// Resolves a variable from the local table, with `$HOME` as a builtin.
fn lookup_variable(name: &str, variables: &HashMap<String, String>) -> Option<String> {
    if let Some(value) = variables.get(name) {
        return Some(value.clone());
    }
    (name == "HOME").then(|| {
        env::var_os("HOME").map(|home| PathBuf::from(home).to_string_lossy().into_owned())
    })?
}

/// The length of the identifier prefix of `value`.
fn identifier_prefix_len(value: &str) -> usize {
    let mut length = 0;
    for (offset, ch) in value.char_indices() {
        if offset == 0 {
            if !is_variable_start(ch) {
                return 0;
            }
        } else if !is_variable_continue(ch) {
            break;
        }
        length = offset + ch.len_utf8();
    }
    length
}

/// Whether `ch` can start a variable name.
fn is_variable_start(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic()
}

/// Whether `ch` can continue a variable name.
fn is_variable_continue(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphanumeric()
}

/// The raw right-hand side of a plain scalar `NAME=value` assignment.
fn assignment_value<'a>(assignment: Node<'_>, text: &'a str) -> Option<&'a str> {
    let name = assignment.child_by_field_name("name")?;
    let value = assignment.child_by_field_name("value")?;
    if text.get(name.end_byte()..value.start_byte())?.trim() != "=" {
        return None;
    }
    let raw = node_text(value, text);
    (!raw.is_empty()).then_some(raw)
}

/// The variables of enclosing `for` loops whose bodies contain `node`.
fn enclosing_loop_variables(node: Node<'_>, text: &str) -> Vec<String> {
    let mut variables = Vec::new();
    let mut current = node.parent();
    while let Some(parent) = current {
        if matches!(parent.kind(), "for_statement" | "terse_for_statement") {
            if let Some(body) = parent.child_by_field_name("body") {
                if node.start_byte() >= body.start_byte() && node.end_byte() <= body.end_byte() {
                    if let Some(variable) = parent.child_by_field_name("variable") {
                        let name = node_text(variable, text);
                        if !name.is_empty() {
                            variables.push(name.to_string());
                        }
                    }
                }
            }
        }
        current = parent.parent();
    }
    variables
}

/// Whether `raw` can be folded without closing over an enclosing loop variable.
fn is_foldable_operand(raw: &str, loop_variables: &[String]) -> bool {
    !loop_variables
        .iter()
        .any(|variable| raw_mentions_variable(raw, variable))
}

/// Whether `raw` contains a `$name` or `${name…}` expansion.
fn raw_mentions_variable(raw: &str, variable: &str) -> bool {
    if variable.is_empty() {
        return false;
    }
    raw.match_indices('$').any(|(index, _)| {
        let after = &raw[index + 1..];
        let candidate = after.strip_prefix('{').unwrap_or(after);
        let length = identifier_prefix_len(candidate);
        length == variable.len() && &candidate[..length] == variable
    })
}

impl Analyzer for ReferenceAnalyzer {
    fn reset(&mut self) {
        self.declarations.clear();
        self.occurrences.clear();
        self.declared.clear();
        self.scopes.clear();
        self.pending_imports.clear();
        self.pending_glob_imports.clear();
        self.variable_assignments.clear();
        self.references.clear();
        self.imports.clear();
        self.glob_imports.clear();
        self.unresolved.clear();
    }

    fn visit(&mut self, node: Node<'_>, text: &str) {
        match node.kind() {
            "function_definition" => {
                self.visit_function(node, text);
                self.scopes.push(HashSet::new());
            }
            "command" => self.visit_command(node, text),
            "for_statement" | "terse_for_statement" => self.visit_for(node, text),
            "variable_assignment" => self.visit_assignment(node, text),
            "simple_variable_name" => self.visit_variable_name(node, text),
            "word" if is_arithmetic_identifier(node) => {
                let name = node_text(node, text);
                if !name.is_empty() {
                    self.refer(Namespace::Variable, name, Extent::from_node(node, text));
                }
            }
            _ => {}
        }
    }

    fn leave(&mut self, node: Node<'_>, text: &str) {
        match node.kind() {
            "function_definition" => {
                self.scopes.pop();
            }
            "declaration_command" => self.leave_declaration(node, text),
            _ => {}
        }
    }
}

/// Extracts a statically-known glob from a loop value or source operand.
///
/// Literal path segments are unquoted; zsh qualifiers and flags are dropped so
/// the result is the underlying glob. Any expansion or substitution refuses
/// the whole value.
fn static_glob(node: Node<'_>, text: &str) -> Option<String> {
    let mut glob = String::new();
    let mut has_glob = false;
    if !append_static_glob(node, text, &mut glob, &mut has_glob) || !has_glob {
        return None;
    }
    Some(glob)
}

/// Appends the static text of `node` to `out`, marking whether a glob pattern
/// was encountered.
fn append_static_glob(node: Node<'_>, text: &str, out: &mut String, has_glob: &mut bool) -> bool {
    match node.kind() {
        "word" | "string_content" => {
            out.push_str(node_text(node, text));
            true
        }
        "raw_string" => {
            let raw = node_text(node, text);
            let inner = raw
                .strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
                .unwrap_or(raw);
            out.push_str(inner);
            true
        }
        "string" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() != "string_content" {
                    return false;
                }
                out.push_str(node_text(child, text));
            }
            true
        }
        "glob_pattern" => {
            *has_glob = true;
            let pattern = node
                .child_by_field_name("pattern")
                .map(|pattern| node_text(pattern, text))
                .unwrap_or_else(|| node_text(node, text));
            out.push_str(strip_zsh_qualifier(pattern));
            true
        }
        "concatenation" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if !append_static_glob(child, text, out, has_glob) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Whether `body` contains a `source` / `.` command that sources `variable`.
fn body_sources_variable(body: Node<'_>, variable: &str, text: &str) -> bool {
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_definition" {
            continue;
        }
        if node.kind() == "command" && command_sources_variable(node, variable, text) {
            return true;
        }

        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

/// Whether `command` is a `source` / `.` command with `variable` as an operand.
fn command_sources_variable(command: Node<'_>, variable: &str, text: &str) -> bool {
    let Some(name_node) = command.child_by_field_name("name") else {
        return false;
    };
    let Some(word) = literal_word(name_node) else {
        return false;
    };
    if !SOURCE_COMMANDS.contains(&node_text(word, text)) {
        return false;
    }
    operands(command, text)
        .into_iter()
        .any(|operand| is_loop_variable_operand(operand, variable, text))
}

/// Whether an operand is exactly the loop variable, optionally quoted or
/// braced: `$f`, `${f}`, `"$f"`, `"${f}"`.
fn is_loop_variable_operand(operand: Node<'_>, variable: &str, text: &str) -> bool {
    let raw = node_text(operand, text);
    let value = raw
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(raw);
    value == format!("${variable}") || value == format!("${{{variable}}}")
}

/// Whether a `word` is an identifier in an arithmetic context: inside
/// `$(( … ))`, a `for (( … ))` header, or an array index.
fn is_arithmetic_identifier(node: Node<'_>) -> bool {
    let mut current = node;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            // Expressions between the identifier and the construct that owns
            // it.
            "unary_expression"
            | "ternary_expression"
            | "binary_expression"
            | "postfix_expression"
            | "parenthesized_expression" => current = parent,
            // The callee's name is a math function, not a variable.
            "arithmetic_call"
                if parent.child_by_field_name("name").map(|name| name.id())
                    == Some(current.id()) =>
            {
                return false;
            }
            "arithmetic_call" => current = parent,
            "arithmetic_expansion" | "c_style_for_statement" => return true,
            // An index is an arithmetic context; a default value is not.
            "subscript" | "variable_ref" | "expansion" => {
                return parent.child_by_field_name("index").map(|index| index.id())
                    == Some(current.id());
            }
            _ => return false,
        }
    }
    false
}

/// The `name` of a `variable_assignment`, unwrapped from a `subscript` so that
/// `INDEXED[1]=x` names `INDEXED`.
fn assignment_name(assignment: Node<'_>) -> Option<Node<'_>> {
    let name = assignment.child_by_field_name("name")?;
    if name.kind() == "subscript" {
        name.child_by_field_name("name")
    } else {
        Some(name)
    }
}

/// Whether a declaration command carries the `-g` global flag.
fn declaration_is_global(command: Node<'_>, text: &str) -> bool {
    arguments(command).into_iter().any(|argument| {
        let argument = node_text(argument, text);
        argument.starts_with('-') && !argument.starts_with("--") && argument.contains('g')
    })
}

/// The variable names declared by a declaration command: assigned names plus
/// bare operands such as `local X`.
fn declaration_variable_names(command: Node<'_>, text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut cursor = command.walk();
    for child in command.named_children(&mut cursor) {
        if child.kind() != "variable_assignment" {
            continue;
        }
        let Some(name) = assignment_name(child) else {
            continue;
        };
        let name = node_text(name, text);
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    for operand in operands(command, text) {
        let name = node_text(operand, text);
        if is_variable_name(name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Whether `name` is a valid variable identifier.
fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_variable_start) && chars.all(is_variable_continue)
}

/// Whether a node sits at the top level of the program, ignoring wrapper
/// `declaration_command`s such as `declare` and `typeset`.
fn is_top_level(node: Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if parent.kind() == "declaration_command" {
            current = parent.parent();
            continue;
        }
        return parent.kind() == "program";
    }
    false
}

/// The leading `word` of an alias operand: the operand itself when it is a
/// bare word, or the first word of a `concatenation` such as `lg="git log"`.
fn alias_name_word(operand: Node<'_>) -> Option<Node<'_>> {
    match operand.kind() {
        "word" => Some(operand),
        "concatenation" => {
            let mut cursor = operand.walk();
            let child = operand.named_children(&mut cursor).next()?;
            (child.kind() == "word").then_some(child)
        }
        _ => None,
    }
}

/// The sole `word` child of a `command_name`, when the command name is a
/// literal.
fn literal_word(command_name: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = command_name.walk();
    let mut children = command_name.named_children(&mut cursor);
    let child = children.next()?;
    (child.kind() == "word" && children.next().is_none()).then_some(child)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tower_lsp_server::ls_types::{Position, Uri};
    use tree_sitter::{Parser, Tree};

    use super::*;
    use crate::analysis::Analyzer;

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

    /// The analyzer after walking and finishing `text` at `path`, parsed on its
    /// own.
    fn analyzer_at(path: &str, text: &str) -> ReferenceAnalyzer {
        let tree = parse(text);
        let mut analyzer = ReferenceAnalyzer::default();
        analyzer.reset();
        crate::analysis::run(&tree, text, &mut [&mut analyzer]);
        analyzer.finish(&uri(path));
        analyzer
    }

    /// The analyzer after walking and finishing `text`, parsed on its own.
    fn analyzer_of(text: &str) -> ReferenceAnalyzer {
        analyzer_at("/tmp/a.zsh", text)
    }

    /// The references the analyzer finds for `text`, parsed on its own.
    fn references_of(text: &str) -> Vec<ItemReferences> {
        analyzer_of(text).references().to_vec()
    }

    fn imports_of(text: &str) -> Vec<Import> {
        analyzer_of(text).imports().to_vec()
    }

    fn glob_imports_of(text: &str) -> Vec<GlobImport> {
        analyzer_of(text).glob_imports().to_vec()
    }

    fn extent(start: (u32, u32), end: (u32, u32)) -> Extent {
        Extent {
            start: Position {
                line: start.0,
                character: start.1,
            },
            end: Position {
                line: end.0,
                character: end.1,
            },
        }
    }

    fn expected(
        namespace: Namespace,
        name: &str,
        declaration: Extent,
        body: Extent,
        refs: &[Extent],
    ) -> ItemReferences {
        ItemReferences {
            namespace,
            name: name.to_string(),
            declaration: Declaration {
                uri: uri("/tmp/a.zsh"),
                name: declaration,
                body,
            },
            refs: refs
                .iter()
                .map(|extent| Reference {
                    uri: uri("/tmp/a.zsh"),
                    extent: *extent,
                })
                .collect(),
        }
    }

    #[test]
    fn function_declaration_and_call() {
        let text = "foo() {\n  echo hi\n}\nfoo bar\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Command,
                "foo",
                extent((0, 0), (0, 3)),
                extent((0, 0), (2, 1)),
                &[extent((3, 0), (3, 3))],
            )]
        );
    }

    #[test]
    fn alias_declaration_and_call() {
        let text = "alias l=lazygit\nl\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Command,
                "l",
                extent((0, 6), (0, 7)),
                extent((0, 0), (0, 15)),
                &[extent((1, 0), (1, 1))],
            )]
        );
    }

    #[test]
    fn quoted_alias_value_splits_operands() {
        let text = "alias lg=\"git log\"\nlg\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Command,
                "lg",
                extent((0, 6), (0, 8)),
                extent((0, 0), (0, 18)),
                &[extent((1, 0), (1, 2))],
            )]
        );
    }

    #[test]
    fn several_aliases_on_one_line_each_declare() {
        let text = "alias a=1 b=2\na\nb\n";
        let references = references_of(text);
        let names: Vec<&str> = references.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(references[0].declaration.name, extent((0, 6), (0, 7)));
        assert_eq!(references[1].declaration.name, extent((0, 10), (0, 11)));
    }

    #[test]
    fn variable_declaration_and_expansion_references() {
        let text = "FOO=bar\necho $FOO ${FOO} \"${FOO[@]}\" ${(k)FOO}\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "FOO",
                extent((0, 0), (0, 3)),
                extent((0, 0), (0, 7)),
                &[
                    extent((1, 6), (1, 9)),
                    extent((1, 12), (1, 15)),
                    extent((1, 20), (1, 23)),
                    extent((1, 34), (1, 37)),
                ],
            )]
        );
    }

    #[test]
    fn arithmetic_identifiers_are_variable_references() {
        let text = "FOO=1\necho $((FOO + 1))\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "FOO",
                extent((0, 0), (0, 3)),
                extent((0, 0), (0, 5)),
                &[extent((1, 8), (1, 11))],
            )]
        );
    }

    #[test]
    fn arithmetic_call_names_are_not_variables() {
        let text = "n=1\necho $((f(n) + n))\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "n",
                extent((0, 0), (0, 1)),
                extent((0, 0), (0, 3)),
                &[extent((1, 10), (1, 11)), extent((1, 15), (1, 16))],
            )]
        );
    }

    #[test]
    fn subscripted_assignment_names_the_base_variable() {
        let text = "INDEXED[1]=x\necho $INDEXED[1]\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "INDEXED",
                extent((0, 0), (0, 7)),
                extent((0, 0), (0, 12)),
                &[extent((1, 6), (1, 13))],
            )]
        );
    }

    #[test]
    fn top_level_declaration_commands_declare_variables() {
        let text = "declare -A ASSOC=([k]=v)\necho ${ASSOC}\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "ASSOC",
                extent((0, 11), (0, 16)),
                extent((0, 11), (0, 24)),
                &[extent((1, 7), (1, 12))],
            )]
        );
    }

    #[test]
    fn nested_assignments_are_not_declared() {
        assert!(references_of("if true; then\n  NESTED=1\nfi\n").is_empty());

        let references = references_of("foo() {\n  local FOO=1\n  echo $FOO\n}\n");
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].name, "foo");
        assert!(references[0].refs.is_empty());
    }

    #[test]
    fn local_references_are_not_top_level_references() {
        let text = "FOO=1\nfoo() {\n  local FOO=2\n  echo $FOO\n}\necho $FOO\n";
        assert_eq!(
            references_of(text),
            [
                expected(
                    Namespace::Variable,
                    "FOO",
                    extent((0, 0), (0, 3)),
                    extent((0, 0), (0, 5)),
                    &[extent((5, 6), (5, 9))],
                ),
                expected(
                    Namespace::Command,
                    "foo",
                    extent((1, 0), (1, 3)),
                    extent((1, 0), (4, 1)),
                    &[],
                ),
            ]
        );
    }

    #[test]
    fn local_references_are_not_unresolved() {
        let text = "foo() {\n  local FOO=1\n  echo $FOO\n}\n";
        let analyzer = analyzer_of(text);
        assert!(analyzer.unresolved().iter().all(|reference| {
            !(reference.namespace == Namespace::Variable && reference.name == "FOO")
        }));
    }

    #[test]
    fn local_visibility_follows_source_order() {
        let text = "FOO=1\nfoo() {\n  echo $FOO\n  local FOO=2\n  echo $FOO\n}\n";
        assert_eq!(
            references_of(text),
            [
                expected(
                    Namespace::Variable,
                    "FOO",
                    extent((0, 0), (0, 3)),
                    extent((0, 0), (0, 5)),
                    &[extent((2, 8), (2, 11))],
                ),
                expected(
                    Namespace::Command,
                    "foo",
                    extent((1, 0), (1, 3)),
                    extent((1, 0), (5, 1)),
                    &[],
                ),
            ]
        );
    }

    #[test]
    fn local_declaration_rhs_resolves_before_the_new_local() {
        let text = "FOO=1\nfoo() {\n  local FOO=$FOO\n  echo $FOO\n}\n";
        assert_eq!(
            references_of(text),
            [
                expected(
                    Namespace::Variable,
                    "FOO",
                    extent((0, 0), (0, 3)),
                    extent((0, 0), (0, 5)),
                    &[extent((2, 13), (2, 16))],
                ),
                expected(
                    Namespace::Command,
                    "foo",
                    extent((1, 0), (1, 3)),
                    extent((1, 0), (4, 1)),
                    &[],
                ),
            ]
        );
    }

    #[test]
    fn local_declaration_inside_transparent_block_is_visible_afterwards() {
        let text = "foo() {\n  if true; then\n    local X\n  fi\n  echo $X\n}\n";
        let analyzer = analyzer_of(text);
        assert!(analyzer.unresolved().iter().all(|reference| {
            !(reference.namespace == Namespace::Variable && reference.name == "X")
        }));
    }

    #[test]
    fn function_locals_do_not_leak_out_of_scope() {
        let text = "foo() {\n  local X=1\n  echo $X\n}\nbar() {\n  echo $X\n}\n";
        let analyzer = analyzer_of(text);
        let unresolved: Vec<&UnresolvedReference> = analyzer
            .unresolved()
            .iter()
            .filter(|reference| reference.namespace == Namespace::Variable && reference.name == "X")
            .collect();
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].reference.extent, extent((5, 8), (5, 9)));
    }

    #[test]
    fn global_declaration_command_does_not_shadow_top_level() {
        let text = "FOO=1\nfoo() {\n  typeset -g FOO=2\n  echo $FOO\n}\n";
        assert_eq!(
            references_of(text),
            [
                expected(
                    Namespace::Variable,
                    "FOO",
                    extent((0, 0), (0, 3)),
                    extent((0, 0), (0, 5)),
                    &[extent((3, 8), (3, 11))],
                ),
                expected(
                    Namespace::Command,
                    "foo",
                    extent((1, 0), (1, 3)),
                    extent((1, 0), (4, 1)),
                    &[],
                ),
            ]
        );
    }

    #[test]
    fn later_top_level_assignment_is_a_reference() {
        let text = "FOO=1\nFOO+=2\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "FOO",
                extent((0, 0), (0, 3)),
                extent((0, 0), (0, 5)),
                &[extent((1, 0), (1, 3))],
            )]
        );
    }

    #[test]
    fn commands_and_variables_are_different_items() {
        let text = "foo=1\nfoo() { echo hi; }\nfoo\necho $foo\n";
        let references = references_of(text);
        assert_eq!(references.len(), 2);
        assert!(references.iter().all(|item| item.name == "foo"));

        let variable = &references[0];
        assert_eq!(variable.declaration.body, extent((0, 0), (0, 5)));
        assert_eq!(
            variable
                .refs
                .iter()
                .map(|item| item.extent)
                .collect::<Vec<_>>(),
            [extent((3, 6), (3, 9))]
        );

        let command = &references[1];
        assert_eq!(command.declaration.body, extent((1, 0), (1, 18)));
        assert_eq!(
            command
                .refs
                .iter()
                .map(|item| item.extent)
                .collect::<Vec<_>>(),
            [extent((2, 0), (2, 3))]
        );
    }

    #[test]
    fn anonymous_functions_declare_nothing() {
        assert!(references_of("() {\n  echo hi\n}\n").is_empty());
    }

    #[test]
    fn variable_in_command_name_position_is_a_reference() {
        let text = "fn=$1\n$fn arg\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "fn",
                extent((0, 0), (0, 2)),
                extent((0, 0), (0, 5)),
                &[extent((1, 1), (1, 3))],
            )]
        );
    }

    #[test]
    fn arguments_are_not_variable_references() {
        let text = "foo=1\necho foo\n";
        let references = references_of(text);
        assert_eq!(references.len(), 1);
        assert!(references[0].refs.is_empty());
    }

    #[test]
    fn expansion_defaults_are_not_variable_references() {
        let text = "bar=1\nFOO=1\necho ${FOO:-bar}\n";
        let references = references_of(text);
        assert_eq!(references.len(), 2);
        assert_eq!(references[0].name, "bar");
        assert!(references[0].refs.is_empty());
        assert_eq!(references[1].name, "FOO");
        assert_eq!(references[1].refs.len(), 1);
    }

    #[test]
    fn array_indices_are_arithmetic_references() {
        let text = "i=1\necho ${ARR[i]}\n";
        assert_eq!(
            references_of(text),
            [expected(
                Namespace::Variable,
                "i",
                extent((0, 0), (0, 1)),
                extent((0, 0), (0, 3)),
                &[extent((1, 11), (1, 12))],
            )]
        );
    }

    #[test]
    fn source_commands_become_imports() {
        let text = concat!(
            "source ~/.zshrc\n",
            ". ./lib.zsh\n",
            "source \"$ZDOTDIR/.zshrc\"\n",
            "source <(echo hi)\n",
            "source *.zsh\n",
            "source a.zsh b.zsh\n",
        );
        let imports = imports_of(text);

        assert_eq!(imports.len(), 6);
        assert!(imports.iter().all(|import| import.uri == uri("/tmp/a.zsh")));
        assert_eq!(imports[0].paths, ["~/.zshrc"]);
        assert_eq!(imports[1].paths, ["./lib.zsh"]);
        assert_eq!(imports[2].paths, ["\"$ZDOTDIR/.zshrc\""]);
        assert_eq!(imports[3].paths, ["<(echo hi)"]);
        assert_eq!(imports[4].paths, ["*.zsh"]);
        assert_eq!(imports[5].paths, ["a.zsh", "b.zsh"]);
    }

    #[test]
    fn glob_imports_cover_direct_sources_and_loops() {
        let text = concat!(
            "source ./lib/*.zsh\n",
            ". ./helpers/**/*(N-.)\n",
            "source ~/.zsh/{aliases,keybindings}.zsh\n",
            "source a.zsh ./lib/*.zsh b.zsh\n",
            "source \"./quoted/*.zsh\"\n",
            "source $ZSH/*.zsh\n",
            "for f in ./loops/*.zsh; do\n",
            "  source $f\n",
            "done\n",
            "for g (./terse/*.zsh) {\n",
            "  . \"${g}\"\n",
            "}\n",
            "for h in ./a/*.zsh ./b/*.zsh; do\n",
            "  source \"$h\"\n",
            "done\n",
        );
        let imports = glob_imports_of(text);
        let globs: Vec<&str> = imports.iter().map(|import| import.glob.as_str()).collect();

        assert_eq!(
            globs,
            [
                "./lib/*.zsh",
                "./helpers/**/*",
                "~/.zsh/{aliases,keybindings}.zsh",
                "./lib/*.zsh",
                "./loops/*.zsh",
                "./terse/*.zsh",
                "./a/*.zsh",
                "./b/*.zsh",
            ]
        );
        assert!(imports.iter().all(|import| import.uri == uri("/tmp/a.zsh")));
    }

    #[test]
    fn variable_table_folds_local_source_operands() {
        let imports = imports_of(concat!(
            "ZSH=/opt/zsh\n",
            "source $ZSH/oh-my-zsh.sh\n",
            "source \"${ZSH}/lib/compfix.zsh\"\n",
        ));

        assert_eq!(imports[0].paths, ["/opt/zsh/oh-my-zsh.sh"]);
        assert_eq!(imports[1].paths, ["/opt/zsh/lib/compfix.zsh"]);
    }

    #[test]
    fn variable_table_uses_assignments_anywhere_in_the_file() {
        let imports = imports_of("source $ZSH/x.zsh\nZSH=/opt/zsh\n");
        assert_eq!(imports[0].paths, ["/opt/zsh/x.zsh"]);
    }

    #[test]
    fn variable_table_refuses_duplicate_and_conditional_assignments() {
        let duplicate = "ZSH=/opt/a\nZSH=/opt/b\nsource $ZSH/x.zsh\n";
        assert_eq!(imports_of(duplicate)[0].paths, ["$ZSH/x.zsh"]);

        let conditional = "if true; then\n  ZSH=/opt/zsh\nfi\nsource $ZSH/x.zsh\n";
        assert_eq!(imports_of(conditional)[0].paths, ["$ZSH/x.zsh"]);
    }

    #[test]
    fn variable_table_folds_tilde_and_home_values() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return;
        };
        let imports = imports_of(concat!(
            "export ZSH=~/.oh-my-zsh\n",
            "source $ZSH/oh-my-zsh.sh\n",
            "source \"$HOME/.aliases\"\n",
            "OTHER=\"$HOME/.other\"\n",
            "source $OTHER/lib.zsh\n",
        ));
        let ohmy = home.join(".oh-my-zsh").join("oh-my-zsh.sh");
        let aliases = home.join(".aliases");
        let other = home.join(".other").join("lib.zsh");

        assert_eq!(imports[0].paths, [ohmy.to_string_lossy().into_owned()]);
        assert_eq!(imports[1].paths, [aliases.to_string_lossy().into_owned()]);
        assert_eq!(imports[2].paths, [other.to_string_lossy().into_owned()]);
    }

    #[test]
    fn variable_table_handles_default_expansion_only_through_known_variable() {
        let known = "ZSH=/opt/zsh\nsource ${ZSH:-/fallback}/oh-my-zsh.sh\n";
        assert_eq!(imports_of(known)[0].paths, ["/opt/zsh/oh-my-zsh.sh"]);

        let unknown = "source ${ZSH:-/fallback}/oh-my-zsh.sh\n";
        assert_eq!(
            imports_of(unknown)[0].paths,
            ["${ZSH:-/fallback}/oh-my-zsh.sh"]
        );

        for operator in [":=", ":?", ":+"] {
            let text = format!("ZSH=/opt/zsh\nsource ${{ZSH{operator}/fallback}}/x.zsh\n");
            assert_eq!(
                imports_of(&text)[0].paths,
                [format!("${{ZSH{operator}/fallback}}/x.zsh")]
            );
        }
    }

    #[test]
    fn single_quoted_variables_do_not_fold() {
        let imports = imports_of("ZSH=/opt/zsh\nsource '$ZSH/x.zsh'\n");
        assert_eq!(imports[0].paths, ["'$ZSH/x.zsh'"]);
    }

    #[test]
    fn variable_table_folds_glob_imports() {
        let text = "ZSH=/opt/zsh\nsource $ZSH/lib/*.zsh\n";
        assert_eq!(imports_of(text)[0].paths, ["/opt/zsh/lib/*.zsh"]);
        assert_eq!(glob_imports_of(text)[0].glob, "/opt/zsh/lib/*.zsh");
    }

    #[test]
    fn variable_table_folds_loop_glob_values() {
        let text = concat!(
            "ZSH=/opt/zsh\n",
            "for f in \"$ZSH\"/lib/*.zsh; do\n",
            "  source $f\n",
            "done\n",
        );
        assert_eq!(glob_imports_of(text)[0].glob, "/opt/zsh/lib/*.zsh");
    }

    #[test]
    fn loop_variables_are_not_folded_from_the_table() {
        let text = concat!(
            "f=/unrelated\n",
            "for f in ./lib/*.zsh; do\n",
            "  source $f\n",
            "done\n",
        );

        assert_eq!(glob_imports_of(text)[0].glob, "./lib/*.zsh");
        assert_eq!(imports_of(text)[0].paths, ["$f"]);
    }

    #[test]
    fn self_directory_variable_values_fold() {
        let imports = imports_of("ROOT=${0:A:h}\nsource $ROOT/lib.zsh\n");
        assert_eq!(imports[0].paths, ["/tmp/lib.zsh"]);
    }

    #[test]
    fn loop_glob_imports_require_sourcing_the_loop_variable() {
        for text in [
            "for f in ./lib/*.zsh; do echo $f; done\n",
            "for f in ./lib/*.zsh; do source other.zsh; done\n",
            "for f in ./lib/*.zsh; do source \"$f/extra\"; done\n",
            "for f in $DYNAMIC/*.zsh; do source $f; done\n",
            "for f in \"./quoted/*.zsh\"; do source $f; done\n",
        ] {
            assert!(glob_imports_of(text).is_empty(), "{text}");
        }

        let guarded = glob_imports_of(concat!(
            "for f in ./lib/*.zsh; do\n",
            "  if [ -f \"$f\" ]; then\n",
            "    source \"$f\"\n",
            "  fi\n",
            "done\n",
        ));
        assert_eq!(guarded.len(), 1);
        assert_eq!(guarded[0].glob, "./lib/*.zsh");
    }

    #[test]
    fn unresolved_references_are_kept_for_the_resolver() {
        let text = "FOO=1\necho $FOO $BAR\nunknown_cmd\n";
        let analyzer = analyzer_of(text);

        assert_eq!(analyzer.references().len(), 1);
        assert_eq!(analyzer.references()[0].refs.len(), 1);

        let unresolved: Vec<(Namespace, &str)> = analyzer
            .unresolved()
            .iter()
            .map(|reference| (reference.namespace, reference.name.as_str()))
            .collect();
        assert_eq!(
            unresolved,
            [
                (Namespace::Command, "echo"),
                (Namespace::Variable, "BAR"),
                (Namespace::Command, "unknown_cmd"),
            ]
        );

        let bar = &analyzer.unresolved()[1];
        assert_eq!(bar.reference.uri, uri("/tmp/a.zsh"));
        assert_eq!(bar.reference.extent, extent((1, 11), (1, 14)));
    }
}
