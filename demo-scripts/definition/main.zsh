#!/usr/bin/env zsh

# A demo for go-to-definition and go-to-declaration: put the cursor on any name
# and jump to where that item is declared.

source ./config.zsh
source ./functions.zsh

# cross-file variable: jumps to its assignment in config.zsh
echo "$GREETING"

# cross-file function: jumps to its definition in functions.zsh
render

# cross-file alias: jumps to its definition in config.zsh
lg

# a variable declared in this file: jumps to its declaration below
LOCAL_COUNTER=0
echo "$LOCAL_COUNTER"

# a local variable inside a function: jumps to its `local` declaration, while
# `$GREETING` here has no local to find and jumps to config.zsh
banner() {
  local prefix="[main]"
  echo "$prefix $GREETING"
}
banner

# nothing declares this name, so there is nowhere to jump
echo "$NOT_DECLARED_ANYWHERE"
