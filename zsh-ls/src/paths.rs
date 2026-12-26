//! Path resolution shared by source-import analysis and diagnostics.

use std::env;
use std::path::{Component, Path, PathBuf};

/// Resolves a raw `source` / `.` operand against its containing document.
///
/// Supports literal paths and self-directory expressions of the form
/// `${0:A:h}` (with `:h` repeatable).
pub(crate) fn resolve_source_path(source_file: &Path, raw: &str) -> Option<PathBuf> {
    let path = self_directory_path(source_file, raw).or_else(|| literal_path(raw))?;
    let absolute = if path.is_absolute() {
        path
    } else {
        source_file.parent()?.join(path)
    };
    Some(normalize_path(&absolute))
}

/// Resolves a `${0:A:h}` / `${0:A:h:h}` prefix against `source_file`'s directory.
pub(crate) fn self_directory_path(source_file: &Path, raw: &str) -> Option<PathBuf> {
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

    let document = absolute_document_path(source_file)?;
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
fn absolute_document_path(source_file: &Path) -> Option<PathBuf> {
    let absolute = if source_file.is_absolute() {
        source_file.to_path_buf()
    } else {
        env::current_dir().ok()?.join(source_file)
    };
    Some(std::fs::canonicalize(&absolute).unwrap_or_else(|_| normalize_path(&absolute)))
}

/// Turns a raw `source` operand into a literal path, rejecting dynamic forms.
pub(crate) fn literal_path(raw: &str) -> Option<PathBuf> {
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
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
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
