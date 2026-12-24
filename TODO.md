- Fix bug: empty assignment selection range is too wide
- Jump to declaration
- Highlight occurrences
- Rename symbol
- Dramatically improve the textmate grammar

## Completion

- Workspace command names (functions + aliases)
- `$PATH` command names
- Variable names after `$` / `${`
- File and directory paths
- `source` / `.` operand: shell files only
- Option names in `setopt` / `unsetopt` / `set -o` / `$options[...]`
- Builtin names
- Builtin flags (`print -`, `read -`, ...)

## Diagnostics

- Parse/syntax errors
- Unknown option name in `setopt` / `unsetopt` / `set -o` / `$options[...]`
- Sourced file does not exist
- Unused local variable
- Unknown option flag to a zsh builtin
- Construct needing `setopt extendedglob`
- `autoload` / `compdef` target does not exist

### Only if diagnostics go fast

- Referenced but never assigned variable
- `cd` without failure check
- `rm` with a variable operand that may be empty

## Hover

- Function definition + signature + comment block
- Variable assignment / declaration attributes
- Option docs in `setopt` / `unsetopt` / `set -o` / `$options[...]`
- Builtin docs
- Special parameter docs
- Expansion flag and glob qualifier docs (`${(q)var}`, `(#q...)`)
- Diagnostic explanation + fix preview

### Only if hover goes fast

- Command resolution (what a command resolves to: function / alias / builtin / `$PATH` path)
