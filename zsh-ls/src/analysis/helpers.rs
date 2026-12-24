//! Helpers shared by the tree-sitter analyses.

use tower_lsp_server::ls_types::{Position, Range};
use tree_sitter::Node;

/// Convert a byte offset in the document into an LSP [`Position`].
pub fn position(byte: usize, text: &str) -> Position {
    let mut byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }

    let line_start = text[..byte].rfind('\n').map_or(0, |index| index + 1);
    Position {
        line: text[..line_start].matches('\n').count() as u32,
        character: text[line_start..byte].encode_utf16().count() as u32,
    }
}

/// The source text of a node.
pub fn node_text<'a>(node: Node<'_>, text: &'a str) -> &'a str {
    node.utf8_text(text.as_bytes()).unwrap_or("")
}

/// The LSP [`Range`] covering a node.
pub fn node_range(node: Node<'_>, text: &str) -> Range {
    Range {
        start: position(node.start_byte(), text),
        end: position(node.end_byte(), text),
    }
}

/// The [`Range`] covering the first `len` bytes of a node, clamped to the node.
pub fn node_prefix_range(node: Node<'_>, len: usize, text: &str) -> Range {
    let start = node.start_byte();
    let len = len.min(node.end_byte() - start);
    Range {
        start: position(start, text),
        end: position(start + len, text),
    }
}

/// The text of a command's `name` (its `command_name` child).
pub fn command_name<'a>(command: Node<'_>, text: &'a str) -> &'a str {
    command
        .child_by_field_name("name")
        .and_then(|name| name.utf8_text(text.as_bytes()).ok())
        .unwrap_or("")
}

/// The `argument` children of a `command`.
pub fn arguments<'a>(command: Node<'a>) -> Vec<Node<'a>> {
    let mut cursor = command.walk();
    command
        .children_by_field_name("argument", &mut cursor)
        .collect()
}

/// The `argument` children of a `command` that aren't options (i.e. whose text
/// doesn't start with `-`).
pub fn operands<'a>(command: Node<'a>, text: &str) -> Vec<Node<'a>> {
    arguments(command)
        .into_iter()
        .filter(|argument| !node_text(*argument, text).starts_with('-'))
        .collect()
}
