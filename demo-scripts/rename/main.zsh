#!/usr/bin/env zsh

# A demo for rename symbol: put the cursor on any name and rename it. Every
# declaration and use of that item is edited, including ones in other files,
# while same-named items in other scopes and mentions in strings or comments
# are left alone.

source ./config.zsh
source ./functions.zsh

# renaming GREETING here rewrites its declaration in config.zsh and its uses in
# this file and functions.zsh
echo "$GREETING"

# renaming render here also rewrites the definition in functions.zsh
render

# renaming lg here also rewrites the alias in config.zsh
lg

# names in strings and comments are not references, so a rename leaves them:
echo "GREETING stays GREETING inside a string"
# render and lg stay untouched in a comment

