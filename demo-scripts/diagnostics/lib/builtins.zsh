#!/usr/bin/env zsh
# Intentionally malformed: unknown flags for zsh builtins.

print -q "unknown print flag"
read -x LINE
typeset -Q VALUE
alias -q broken="echo broken"
builtin print -q "unknown flag through builtin"
