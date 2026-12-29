#!/usr/bin/env zsh
# Intentionally malformed cross-file diagnostics demo.
#
# Open this file to exercise unknown options, unknown builtin flags, missing
# sources, unused locals, and syntax errors. Every file under diagnostics/ is
# malformed on purpose.

source ./lib/options.zsh
source ./lib/builtins.zsh
source ./lib/syntax.zsh

# Unknown option name.
setopt definitely_not_an_option

# Bare closing parenthesis.
echo )
