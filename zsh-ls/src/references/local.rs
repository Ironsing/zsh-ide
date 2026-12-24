//! Function-local variable references.

use std::collections::{HashMap, HashSet};

use tower_lsp_server::ls_types::{Location, Position, Uri};
use tree_sitter::Node;

use crate::analysis::{Analyzer, DocumentContext};
use crate::syntax::node_text;

use super::common::{
    Declaration, Extent, ItemReferences, Namespace, Reference, assignment_name,
    declaration_is_global, declared_locals, is_arithmetic_identifier,
};

/// A local variable item collected during traversal, before its URI is known.
#[derive(Debug)]
struct PendingLocalItem {
    name: String,
    name_extent: Extent,
    body: Extent,
    refs: Vec<Extent>,
}

/// Collects references to function-local variables.
///
/// Call [`Self::finish`] with the document's URI after the walk to build
/// [`Self::references`].
#[derive(Debug, Default)]
pub struct LocalReferenceAnalyzer {
    /// Active function scopes, outwards-in. Each frame maps a local name to the
    /// index of its item in `pending`.
    scopes: Vec<HashMap<String, usize>>,
    pending: Vec<PendingLocalItem>,
    references: Vec<ItemReferences>,
}

impl LocalReferenceAnalyzer {
    /// The local-variable references found, one entry per declaration, in
    /// declaration order. Only valid after [`Self::finish`].
    pub fn references(&self) -> &[ItemReferences] {
        &self.references
    }

    /// The reference locations for the local variable at `position` in `uri`.
    pub fn references_at(
        &self,
        uri: &Uri,
        position: Position,
        include_declaration: bool,
    ) -> Option<Vec<Location>> {
        let item = self
            .references
            .iter()
            .find(|item| item.contains_at(uri, position))?;
        Some(item.locations(include_declaration))
    }

    /// Builds the final document-local results for the document at `uri`.
    pub fn finish(&mut self, uri: &Uri) {
        self.references.clear();
        for item in &self.pending {
            self.references.push(ItemReferences {
                namespace: Namespace::Variable,
                name: item.name.clone(),
                declaration: Declaration {
                    uri: uri.clone(),
                    name: item.name_extent,
                    body: item.body,
                },
                refs: item
                    .refs
                    .iter()
                    .map(|extent| Reference {
                        uri: uri.clone(),
                        extent: *extent,
                    })
                    .collect(),
            });
        }
    }

    /// Finds the innermost visible binding for `name`, following zsh's dynamic
    /// scoping through enclosing function definitions.
    fn lookup(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    /// Records a reference to the innermost visible binding for `name`, if one
    /// exists.
    fn record_reference(&mut self, name: &str, extent: Extent) {
        let Some(index) = self.lookup(name) else {
            return;
        };
        self.pending[index].refs.push(extent);
    }
    /// Starts a new item for each declaration in the command and binds the
    /// name to it in the innermost function frame, shadowing any earlier
    /// declaration of the same name there. The names become visible only after
    /// the command's children have been visited, so a right-hand side resolves
    /// before the new locals.
    fn leave_declaration(&mut self, command: Node<'_>, text: &str) {
        if self.scopes.is_empty() || declaration_is_global(command, text) {
            return;
        }
        let mut created = HashSet::new();
        for declaration in declared_locals(command, text) {
            let existing = self
                .scopes
                .last()
                .and_then(|scope| scope.get(&declaration.name).copied())
                .filter(|index| created.contains(index));
            match existing {
                Some(index) => self.pending[index].refs.push(declaration.name_extent),
                None => {
                    let index = self.pending.len();
                    self.pending.push(PendingLocalItem {
                        name: declaration.name.clone(),
                        name_extent: declaration.name_extent,
                        body: declaration.body,
                        refs: Vec::new(),
                    });
                    created.insert(index);
                    if let Some(scope) = self.scopes.last_mut() {
                        scope.insert(declaration.name, index);
                    }
                }
            }
        }
    }

    /// An assignment to an already-visible local is a reference to it.
    fn visit_assignment(&mut self, assignment: Node<'_>, text: &str) {
        if assignment
            .parent()
            .is_some_and(|parent| parent.kind() == "declaration_command")
        {
            return;
        }
        let Some(name_node) = assignment_name(assignment) else {
            return;
        };
        let name = node_text(name_node, text);
        if name.is_empty() {
            return;
        }
        self.record_reference(name, Extent::from_node(name_node, text));
    }

    /// Records a variable name occurrence if it resolves to a local.
    fn visit_variable_name(&mut self, node: Node<'_>, text: &str) {
        let name = node_text(node, text);
        if name.is_empty() {
            return;
        }
        self.record_reference(name, Extent::from_node(node, text));
    }
}

impl Analyzer for LocalReferenceAnalyzer {
    fn reset(&mut self) {
        self.scopes.clear();
        self.pending.clear();
        self.references.clear();
    }

    fn visit(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        let text = context.text();
        match node.kind() {
            "function_definition" => self.scopes.push(HashMap::new()),
            "variable_assignment" => self.visit_assignment(node, text),
            "simple_variable_name" => self.visit_variable_name(node, text),
            "word" if is_arithmetic_identifier(node) => {
                let name = node_text(node, text);
                if !name.is_empty() {
                    self.record_reference(name, Extent::from_node(node, text));
                }
            }
            _ => {}
        }
    }

    fn leave(&mut self, node: Node<'_>, context: &DocumentContext<'_>) {
        let text = context.text();
        match node.kind() {
            "function_definition" => {
                self.scopes.pop();
            }
            "declaration_command" => self.leave_declaration(node, text),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use tower_lsp_server::ls_types::{Position, Uri};
    use tree_sitter::{Parser, Tree};

    use super::*;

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

    fn references_of(text: &str) -> Vec<ItemReferences> {
        let tree = parse(text);
        let uri = uri("/tmp/a.zsh");
        let context = DocumentContext::new(&uri, text);
        let mut analyzer = LocalReferenceAnalyzer::default();
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [&mut analyzer]);
        analyzer.finish(&uri);
        analyzer.references().to_vec()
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

    fn expected(name: &str, declaration: Extent, body: Extent, refs: &[Extent]) -> ItemReferences {
        ItemReferences {
            namespace: Namespace::Variable,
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
    fn references_at_finds_declaration_and_references() {
        let text = "foo() {\n  local X=1\n  echo $X\n}\n";
        let tree = parse(text);
        let uri = uri("/tmp/a.zsh");
        let context = DocumentContext::new(&uri, text);
        let mut analyzer = LocalReferenceAnalyzer::default();
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [&mut analyzer]);
        analyzer.finish(&uri);

        let location = |start: (u32, u32), end: (u32, u32)| Location {
            uri: uri.clone(),
            range: extent(start, end).into(),
        };
        let reference = location((2, 8), (2, 9));
        let declaration = location((1, 8), (1, 9));
        let position = Position {
            line: 1,
            character: 8,
        };

        assert_eq!(
            analyzer.references_at(&uri, position, false),
            Some(vec![reference.clone()])
        );
        assert_eq!(
            analyzer.references_at(&uri, position, true),
            Some(vec![declaration, reference])
        );
        assert_eq!(
            analyzer.references_at(&uri, Position::new(0, 0), true),
            None
        );
    }

    #[test]
    fn local_declaration_and_references() {
        let text = "foo() {\n  local X=1\n  echo $X\n}\n";
        assert_eq!(
            references_of(text),
            [expected(
                "X",
                extent((1, 8), (1, 9)),
                extent((1, 8), (1, 11)),
                &[extent((2, 8), (2, 9))],
            )]
        );
    }

    #[test]
    fn inner_function_inherits_outer_local() {
        let text = "outer() {\n  local X=1\n  inner() {\n    echo $X\n  }\n}\n";
        assert_eq!(
            references_of(text),
            [expected(
                "X",
                extent((1, 8), (1, 9)),
                extent((1, 8), (1, 11)),
                &[extent((3, 10), (3, 11))],
            )]
        );
    }

    #[test]
    fn inner_local_shadows_outer_after_declaration() {
        let text = concat!(
            "outer() {\n",
            "  local X=1\n",
            "  inner() {\n",
            "    local X=$X\n",
            "    echo $X\n",
            "  }\n",
            "  echo $X\n",
            "}\n",
        );
        assert_eq!(
            references_of(text),
            [
                expected(
                    "X",
                    extent((1, 8), (1, 9)),
                    extent((1, 8), (1, 11)),
                    &[extent((3, 13), (3, 14)), extent((6, 8), (6, 9))],
                ),
                expected(
                    "X",
                    extent((3, 10), (3, 11)),
                    extent((3, 10), (3, 14)),
                    &[extent((4, 10), (4, 11))],
                ),
            ]
        );
    }

    #[test]
    fn same_named_locals_in_separate_functions_are_distinct_items() {
        let text = concat!(
            "foo() {\n",
            "  local X=1\n",
            "  echo $X\n",
            "}\n",
            "bar() {\n",
            "  local X=2\n",
            "  echo $X\n",
            "}\n",
        );
        assert_eq!(
            references_of(text),
            [
                expected(
                    "X",
                    extent((1, 8), (1, 9)),
                    extent((1, 8), (1, 11)),
                    &[extent((2, 8), (2, 9))],
                ),
                expected(
                    "X",
                    extent((5, 8), (5, 9)),
                    extent((5, 8), (5, 11)),
                    &[extent((6, 8), (6, 9))],
                ),
            ]
        );
    }

    #[test]
    fn redeclaration_starts_a_new_item() {
        let text = concat!(
            "foo() {\n",
            "  local X=1\n",
            "  echo $X\n",
            "  local X=2\n",
            "  echo $X\n",
            "}\n",
        );
        assert_eq!(
            references_of(text),
            [
                expected(
                    "X",
                    extent((1, 8), (1, 9)),
                    extent((1, 8), (1, 11)),
                    &[extent((2, 8), (2, 9))],
                ),
                expected(
                    "X",
                    extent((3, 8), (3, 9)),
                    extent((3, 8), (3, 11)),
                    &[extent((4, 8), (4, 9))],
                ),
            ]
        );
    }

    #[test]
    fn redeclaration_rhs_references_the_previous_binding() {
        let text = concat!(
            "foo() {\n",
            "  local X=1\n",
            "  local X=$X\n",
            "  echo $X\n",
            "}\n",
        );
        assert_eq!(
            references_of(text),
            [
                expected(
                    "X",
                    extent((1, 8), (1, 9)),
                    extent((1, 8), (1, 11)),
                    &[extent((2, 11), (2, 12))],
                ),
                expected(
                    "X",
                    extent((2, 8), (2, 9)),
                    extent((2, 8), (2, 12)),
                    &[extent((3, 8), (3, 9))],
                ),
            ]
        );
    }

    #[test]
    fn references_at_selects_the_redeclaration_under_the_cursor() {
        let text = concat!(
            "foo() {\n",
            "  local X=1\n",
            "  echo $X\n",
            "  local X=2\n",
            "  echo $X\n",
            "}\n",
        );
        let tree = parse(text);
        let uri = uri("/tmp/a.zsh");
        let context = DocumentContext::new(&uri, text);
        let mut analyzer = LocalReferenceAnalyzer::default();
        analyzer.reset();
        crate::analysis::run(&tree, &context, &mut [&mut analyzer]);
        analyzer.finish(&uri);

        let location = |start: (u32, u32), end: (u32, u32)| Location {
            uri: uri.clone(),
            range: extent(start, end).into(),
        };
        let first = Position::new(1, 8);
        let second = Position::new(3, 8);

        assert_eq!(
            analyzer.references_at(&uri, first, true),
            Some(vec![location((1, 8), (1, 9)), location((2, 8), (2, 9)),])
        );
        assert_eq!(
            analyzer.references_at(&uri, Position::new(2, 8), true),
            Some(vec![location((1, 8), (1, 9)), location((2, 8), (2, 9)),])
        );
        assert_eq!(
            analyzer.references_at(&uri, second, true),
            Some(vec![location((3, 8), (3, 9)), location((4, 8), (4, 9)),])
        );
    }

    #[test]
    fn assignment_to_local_is_a_reference() {
        let text = "foo() {\n  local X=1\n  X=2\n}\n";
        assert_eq!(
            references_of(text),
            [expected(
                "X",
                extent((1, 8), (1, 9)),
                extent((1, 8), (1, 11)),
                &[extent((2, 2), (2, 3))],
            )]
        );
    }

    #[test]
    fn local_declaration_inside_if_is_visible_afterwards() {
        let text = "foo() {\n  if true; then\n    local X=1\n  fi\n  echo $X\n}\n";
        assert_eq!(
            references_of(text),
            [expected(
                "X",
                extent((2, 10), (2, 11)),
                extent((2, 10), (2, 13)),
                &[extent((4, 8), (4, 9))],
            )]
        );
    }

    #[test]
    fn bare_local_declaration_is_an_item() {
        let text = "foo() {\n  local X\n  echo $X\n}\n";
        assert_eq!(
            references_of(text),
            [expected(
                "X",
                extent((1, 8), (1, 9)),
                extent((1, 2), (1, 9)),
                &[extent((2, 8), (2, 9))],
            )]
        );
    }

    #[test]
    fn several_bare_locals_in_one_command_are_items() {
        let text = "foo() {\n  local X Y\n  echo $X $Y\n}\n";
        let references = references_of(text);
        let names: Vec<&str> = references.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["X", "Y"]);
        assert_eq!(references[0].refs[0].extent, extent((2, 8), (2, 9)));
        assert_eq!(references[1].refs[0].extent, extent((2, 11), (2, 12)));
    }

    #[test]
    fn global_declaration_is_ignored() {
        assert!(references_of("foo() {\n  local -g X=1\n  echo $X\n}\n").is_empty());
    }
}
