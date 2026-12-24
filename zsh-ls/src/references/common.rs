//! Shared reference model and path/glob helpers.

use std::env;
use std::path::{Component, Path, PathBuf};

use tower_lsp_server::ls_types::{Location, Position, Range, Uri};
use tree_sitter::Node;

use crate::syntax::{arguments, node_text, operands, position};

/// The range of a name in a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub start: Position,
    pub end: Position,
}

impl Extent {
    /// Whether `position` lies within the extent, excluding its end.
    pub fn contains(&self, position: Position) -> bool {
        (self.start.line, self.start.character) <= (position.line, position.character)
            && (position.line, position.character) < (self.end.line, self.end.character)
    }

    /// The [`Extent`] covering a node.
    pub(super) fn from_node(node: Node<'_>, text: &str) -> Self {
        Self {
            start: position(node.start_byte(), text),
            end: position(node.end_byte(), text),
        }
    }

    /// The [`Extent`] covering the first `len` bytes of a node, clamped to the node.
    pub(super) fn prefix(node: Node<'_>, len: usize, text: &str) -> Self {
        let start = node.start_byte();
        let len = len.min(node.end_byte() - start);
        Self {
            start: position(start, text),
            end: position(start + len, text),
        }
    }
}

impl From<Extent> for Range {
    fn from(extent: Extent) -> Self {
        Range {
            start: extent.start,
            end: extent.end,
        }
    }
}

/// One occurrence of an item's name in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// The document the occurrence is in.
    pub uri: Uri,
    /// The extent covering the name at the occurrence.
    pub extent: Extent,
}

/// Where an item is declared, in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    /// The document the declaration is in.
    pub uri: Uri,
    /// The extent covering the declared name.
    pub name: Extent,
    /// The extent covering the whole declaration: `foo() { … }`, `alias l=…`,
    /// `FOO=…`.
    pub body: Extent,
}

/// All the references found to one named, importable item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemReferences {
    /// Which namespace the item lives in.
    pub namespace: Namespace,
    /// The item's name: `foo`, `l`, `FOO` (without any subscript).
    pub name: String,
    /// Where the item is declared.
    pub declaration: Declaration,
    /// One entry per reference to the item, declaration sites excluded. A
    /// resolver may add references from other documents.
    pub refs: Vec<Reference>,
}

impl ItemReferences {
    /// Whether `uri` has a declaration or reference at `position` for this item.
    pub fn contains_at(&self, uri: &Uri, position: Position) -> bool {
        (self.declaration.uri == *uri && self.declaration.name.contains(position))
            || self
                .refs
                .iter()
                .any(|reference| reference.uri == *uri && reference.extent.contains(position))
    }

    /// The reference locations, in document order, with the declaration first
    /// when `include_declaration` is set.
    pub fn locations(&self, include_declaration: bool) -> Vec<Location> {
        let mut locations = Vec::new();
        if include_declaration {
            locations.push(Location {
                uri: self.declaration.uri.clone(),
                range: self.declaration.name.into(),
            });
        }
        locations.extend(self.refs.iter().map(|reference| Location {
            uri: reference.uri.clone(),
            range: reference.extent.into(),
        }));
        locations
    }
}

/// A `source` or `.` command found in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The document the source command is in.
    pub uri: Uri,
    /// The command's path arguments, in order.
    ///
    /// Operands folded from the document's local variable table are emitted
    /// ready to resolve. Unfolded operands keep their raw text — quotes,
    /// expansions and globs included — so the resolver can reject them.
    pub paths: Vec<String>,
}

/// A glob used by a loop or a direct `source` / `.` command.
///
/// This only wraps the underlying glob; expanding it is the resolver's job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobImport {
    /// The document the glob is in.
    pub uri: Uri,
    /// The glob pattern, after local variable folding, without quotes or zsh
    /// qualifiers.
    pub glob: String,
}

/// An occurrence of a name that has no declaration in its own document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedReference {
    /// Which namespace the name lives in.
    pub namespace: Namespace,
    /// The referenced name.
    pub name: String,
    /// Where the occurrence is.
    pub reference: Reference,
}

/// A borrowed view of one document's finished reference results.
#[derive(Debug, Clone, Copy)]
pub struct ReferenceResults<'a> {
    /// Declared items and their document-local references.
    pub items: &'a [ItemReferences],
    /// `source` / `.` commands found in the document.
    pub imports: &'a [Import],
    /// Globs sourced through loops or direct `source` / `.` commands.
    pub glob_imports: &'a [GlobImport],
    /// Reference occurrences with no declaration in this document.
    pub unresolved: &'a [UnresolvedReference],
}

/// Which namespace a name lives in. Commands (functions and aliases) and
/// variables can share a spelling without being the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    Command,
    Variable,
}

/// Whether a component contains wildcard syntax.
pub(super) fn has_wildcard(component: &str) -> bool {
    component
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | ']'))
}

/// Whether `name` matches one glob component.
pub(super) fn matches_component(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    wildcard_match(
        &pattern.chars().collect::<Vec<_>>(),
        &name.chars().collect::<Vec<_>>(),
    )
}

/// Matches `name` against a single-component glob pattern.
fn wildcard_match(pattern: &[char], name: &[char]) -> bool {
    /// Matches the remaining pattern and name from their current positions,
    /// memoizing results by position.
    fn go(
        pattern: &[char],
        name: &[char],
        pattern_index: usize,
        name_index: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(result) = memo[pattern_index][name_index] {
            return result;
        }

        let result = if pattern_index == pattern.len() {
            name_index == name.len()
        } else {
            match pattern[pattern_index] {
                '*' => {
                    go(pattern, name, pattern_index + 1, name_index, memo)
                        || (name_index < name.len()
                            && go(pattern, name, pattern_index, name_index + 1, memo))
                }
                '?' => {
                    name_index < name.len()
                        && go(pattern, name, pattern_index + 1, name_index + 1, memo)
                }
                '[' => {
                    if name_index == name.len() {
                        false
                    } else if let Some((matched, next)) =
                        match_char_class(pattern, pattern_index, name[name_index])
                    {
                        matched && go(pattern, name, next, name_index + 1, memo)
                    } else {
                        name[name_index] == '['
                            && go(pattern, name, pattern_index + 1, name_index + 1, memo)
                    }
                }
                '\\' => {
                    let literal = if pattern_index + 1 < pattern.len() {
                        pattern[pattern_index + 1]
                    } else {
                        '\\'
                    };
                    let next = if pattern_index + 1 < pattern.len() {
                        pattern_index + 2
                    } else {
                        pattern_index + 1
                    };
                    name_index < name.len()
                        && name[name_index] == literal
                        && go(pattern, name, next, name_index + 1, memo)
                }
                literal => {
                    name_index < name.len()
                        && name[name_index] == literal
                        && go(pattern, name, pattern_index + 1, name_index + 1, memo)
                }
            }
        };

        memo[pattern_index][name_index] = Some(result);
        result
    }

    let mut memo = vec![vec![None; name.len() + 1]; pattern.len() + 1];
    go(pattern, name, 0, 0, &mut memo)
}

/// Matches one character against a `[...]` class starting at `start`.
fn match_char_class(pattern: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut index = start + 1;
    if index >= pattern.len() {
        return None;
    }
    let negate = matches!(pattern[index], '!' | '^');
    if negate {
        index += 1;
    }

    let mut matched = false;
    let mut first = true;
    while index < pattern.len() {
        if pattern[index] == ']' && !first {
            return Some((matched ^ negate, index + 1));
        }
        if index + 2 < pattern.len() && pattern[index + 1] == '-' && pattern[index + 2] != ']' {
            if pattern[index] <= ch && ch <= pattern[index + 2] {
                matched = true;
            }
            index += 3;
        } else {
            if pattern[index] == ch {
                matched = true;
            }
            index += 1;
        }
        first = false;
    }
    None
}

/// Expands zsh-style brace alternatives such as `{a,b}` before globbing.
pub(super) fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some((close, alternatives)) = brace_alternatives(pattern, open) else {
        return vec![pattern.to_string()];
    };
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    let mut expanded = Vec::new();
    for alternative in alternatives {
        let candidate = format!("{prefix}{alternative}{suffix}");
        expanded.extend(expand_braces(&candidate));
    }
    expanded
}

/// Finds the closing brace and top-level comma-separated alternatives.
fn brace_alternatives(pattern: &str, open: usize) -> Option<(usize, Vec<String>)> {
    let mut depth = 0usize;
    let mut start = open + 1;
    let mut alternatives = Vec::new();
    let mut has_comma = false;

    for (offset, ch) in pattern[open..].char_indices() {
        let index = open + offset;
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    alternatives.push(pattern[start..index].to_string());
                    return has_comma.then_some((index, alternatives));
                }
            }
            ',' if depth == 1 => {
                alternatives.push(pattern[start..index].to_string());
                start = index + 1;
                has_comma = true;
            }
            _ => {}
        }
    }
    None
}

/// Resolves a `${0:A:h}` / `${0:A:h:h}` prefix against `source`'s directory.
pub(super) fn self_directory_path(source: &Uri, raw: &str) -> Option<PathBuf> {
    let (value, double_quoted) = expansion_operand(raw)?;
    let rest = value.strip_prefix("${0:")?;
    let end = rest.find('}')?;
    let modifiers = &rest[..end];
    let suffix = &rest[end + 1..];

    let mut parts = modifiers.split(':');
    if parts.next()? != "A" {
        return None;
    }
    let mut parents = 0;
    for part in parts {
        if part != "h" {
            return None;
        }
        parents += 1;
    }
    if parents == 0 || !literal_suffix(suffix, double_quoted) {
        return None;
    }

    let document = absolute_document_path(source)?;
    let mut directory = document.parent()?.to_path_buf();
    for _ in 1..parents {
        match directory.parent() {
            Some(parent) => directory = parent.to_path_buf(),
            None => break,
        }
    }

    if suffix.is_empty() {
        return Some(directory);
    }
    let relative = suffix
        .strip_prefix('/')
        .or_else(|| suffix.strip_prefix(std::path::MAIN_SEPARATOR))?;
    let relative = relative.trim_start_matches(|ch| ch == '/' || ch == std::path::MAIN_SEPARATOR);
    Some(directory.join(relative))
}

/// The inner text of an operand that may expand, and whether it was
/// double-quoted. Single-quoted operands never expand.
fn expansion_operand(raw: &str) -> Option<(&str, bool)> {
    let bytes = raw.as_bytes();
    if raw.len() >= 2 && bytes[0] == b'\'' && bytes[raw.len() - 1] == b'\'' {
        return None;
    }
    if raw.len() >= 2 && bytes[0] == b'"' && bytes[raw.len() - 1] == b'"' {
        return Some((&raw[1..raw.len() - 1], true));
    }
    Some((raw, false))
}

/// Whether the text following a self-directory expansion is literal.
fn literal_suffix(suffix: &str, double_quoted: bool) -> bool {
    if double_quoted {
        !has_expansion(suffix)
    } else {
        !has_unquoted_metacharacter(suffix)
    }
}

/// Canonicalises the document path like zsh `:A`, falling back to lexical
/// normalisation for paths that do not exist on disk yet.
fn absolute_document_path(source: &Uri) -> Option<PathBuf> {
    let path = source.to_file_path()?.into_owned();
    let absolute = if path.is_absolute() {
        path
    } else {
        env::current_dir().ok()?.join(path)
    };
    Some(std::fs::canonicalize(&absolute).unwrap_or_else(|_| normalize_path(&absolute)))
}

/// Turns a raw `source` operand into a literal path, rejecting dynamic forms.
pub(super) fn literal_path(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }

    let bytes = raw.as_bytes();
    let quoted =
        raw.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes[0] == bytes[bytes.len() - 1];
    let value = if quoted {
        let inner = &raw[1..raw.len() - 1];
        if inner.is_empty() || (bytes[0] == b'"' && has_expansion(inner)) {
            return None;
        }
        inner
    } else {
        if raw.starts_with('=') || has_unquoted_metacharacter(raw) {
            return None;
        }
        raw
    };

    if !quoted && (value == "~" || value.starts_with("~/")) {
        let home = env::var_os("HOME").map(PathBuf::from)?;
        return Some(if value == "~" {
            home
        } else {
            home.join(&value[2..])
        });
    }
    if !quoted && value.starts_with('~') {
        return None;
    }
    Some(PathBuf::from(value))
}

/// Whether an unquoted operand contains zsh expansion or glob syntax.
fn has_unquoted_metacharacter(value: &str) -> bool {
    value.chars().any(|ch| {
        matches!(
            ch,
            '$' | '`'
                | '*'
                | '?'
                | '['
                | '{'
                | '}'
                | '('
                | ')'
                | '<'
                | '>'
                | '|'
                | ';'
                | '&'
                | '\\'
                | '\''
                | '"'
                | '\n'
        )
    })
}

/// Whether a double-quoted value contains an unescaped expansion.
fn has_expansion(value: &str) -> bool {
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '$' | '`' => return true,
            _ => {}
        }
    }
    false
}

/// Lexically removes `.` and folds `..` without touching the filesystem.
pub(super) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Removes a trailing zsh glob qualifier or modifier such as `(N-.)` or `(:h)`.
pub(super) fn strip_zsh_qualifier(pattern: &str) -> &str {
    let Some(inner) = pattern.strip_suffix(')') else {
        return pattern;
    };
    let Some(open) = inner.rfind('(') else {
        return pattern;
    };
    let qualifier = &inner[open + 1..];
    if qualifier.is_empty() {
        return pattern;
    }
    let valid = if let Some(rest) = qualifier.strip_prefix("#q") {
        !rest.is_empty() && rest.chars().all(is_qualifier_char)
    } else if qualifier.starts_with(':') {
        qualifier.chars().skip(1).next().is_some()
    } else {
        qualifier.chars().all(is_qualifier_char)
    };
    if valid { &pattern[..open] } else { pattern }
}

/// Characters accepted in a zsh glob qualifier.
fn is_qualifier_char(ch: char) -> bool {
    ch.is_ascii_digit() || "./*@=p%-^rwxugoaLkmcFNDMsShHbBfdAtIYOnPqUGzZ+".contains(ch)
}

/// A local variable declared by a declaration command.
#[derive(Debug, Clone)]
pub(super) struct DeclaredLocal {
    pub(super) name: String,
    pub(super) name_extent: Extent,
    pub(super) body: Extent,
}

/// Whether `ch` can start a variable name.
pub(super) fn is_variable_start(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic()
}

/// Whether `ch` can continue a variable name.
pub(super) fn is_variable_continue(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphanumeric()
}

/// Whether `name` is a valid variable identifier.
fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_variable_start) && chars.all(is_variable_continue)
}

/// Whether a declaration command carries the `-g` global flag.
pub(super) fn declaration_is_global(command: Node<'_>, text: &str) -> bool {
    arguments(command).into_iter().any(|argument| {
        let argument = node_text(argument, text);
        argument.starts_with('-') && !argument.starts_with("--") && argument.contains('g')
    })
}

/// The local variables declared by a declaration command: assigned names plus
/// bare operands such as `local X`, in source order.
pub(super) fn declared_locals(command: Node<'_>, text: &str) -> Vec<DeclaredLocal> {
    let mut locals = Vec::new();
    let mut cursor = command.walk();
    for child in command.named_children(&mut cursor) {
        if child.kind() != "variable_assignment" {
            continue;
        }
        let Some(name_node) = assignment_name(child) else {
            continue;
        };
        let name = node_text(name_node, text);
        if name.is_empty() {
            continue;
        }
        locals.push(DeclaredLocal {
            name: name.to_string(),
            name_extent: Extent::from_node(name_node, text),
            body: Extent::from_node(child, text),
        });
    }

    let command_body = Extent::from_node(command, text);
    for operand in operands(command, text) {
        let name = node_text(operand, text);
        if !is_variable_name(name) {
            continue;
        }
        locals.push(DeclaredLocal {
            name: name.to_string(),
            name_extent: Extent::from_node(operand, text),
            body: command_body,
        });
    }
    locals.sort_by_key(|local| {
        (
            local.name_extent.start.line,
            local.name_extent.start.character,
        )
    });
    locals
}

/// Whether a `word` is an identifier in an arithmetic context: inside
/// `$(( … ))`, a `for (( … ))` header, or an array index.
pub(super) fn is_arithmetic_identifier(node: Node<'_>) -> bool {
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
pub(super) fn assignment_name(assignment: Node<'_>) -> Option<Node<'_>> {
    let name = assignment.child_by_field_name("name")?;
    if name.kind() == "subscript" {
        name.child_by_field_name("name")
    } else {
        Some(name)
    }
}

#[cfg(test)]
mod tests {
    use tower_lsp_server::ls_types::{Location, Position, Uri};
    use tree_sitter::{Parser, Tree};

    use super::super::global::GlobalReferenceAnalyzer;
    use super::*;
    use crate::analysis::{Analyzer, DocumentContext};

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
    fn analyzer_at(path: &str, text: &str) -> GlobalReferenceAnalyzer {
        let tree = parse(text);
        let uri = uri(path);
        let context = DocumentContext::new(&uri, text);
        let mut analyzer = GlobalReferenceAnalyzer::default();
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [&mut analyzer]);
        analyzer.finish(&uri);
        analyzer
    }

    /// The analyzer after walking and finishing `text`, parsed on its own.
    fn analyzer_of(text: &str) -> GlobalReferenceAnalyzer {
        analyzer_at("/tmp/a.zsh", text)
    }

    /// The references the analyzer finds for `text`, parsed on its own.
    fn references_of(text: &str) -> Vec<ItemReferences> {
        analyzer_of(text).references().to_vec()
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

    #[test]
    fn contains_gates_on_names_only() {
        let references = references_of("FOO=bar\necho $FOO\n");
        let foo = &references[0];
        let document = uri("/tmp/a.zsh");
        assert!(foo.contains_at(
            &document,
            Position {
                line: 0,
                character: 0,
            }
        ));
        // The end of an extent is excluded.
        assert!(!foo.contains_at(
            &document,
            Position {
                line: 0,
                character: 3,
            }
        ));
        assert!(foo.contains_at(
            &document,
            Position {
                line: 1,
                character: 6,
            }
        ));
        // `echo` is not part of any name.
        assert!(!foo.contains_at(
            &document,
            Position {
                line: 1,
                character: 1,
            }
        ));
        // Positions in other documents do not match.
        assert!(!foo.contains_at(
            &uri("/tmp/b.zsh"),
            Position {
                line: 0,
                character: 0,
            }
        ));
    }

    #[test]
    fn locations_include_the_declaration_only_when_asked() {
        let references = references_of("FOO=bar\necho $FOO\n");
        let item = &references[0];
        let location = |extent: Extent| Location {
            uri: uri("/tmp/a.zsh"),
            range: extent.into(),
        };

        assert_eq!(item.locations(false), [location(extent((1, 6), (1, 9)))]);
        assert_eq!(
            item.locations(true),
            [
                location(extent((0, 0), (0, 3))),
                location(extent((1, 6), (1, 9))),
            ]
        );
    }
}
