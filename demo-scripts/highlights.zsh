#!/usr/bin/env zsh

# A script for exercising document highlights: put the cursor on any name and
# every occurrence of the same item in this file should be highlighted.

# --- top-level variable: declaration, use, reassignment ---
GREETING=hello
echo "$GREETING, world"
GREETING="$GREETING!"

# a separately declared variable stays separate even with a similar name
GREETING_EXTRA=more
echo "$GREETING_EXTRA"

# --- top-level function: definition and calls ---
greet() {
  echo "$GREETING"
}

greet
greet "$GREETING"

# --- alias: definition and use ---
alias ll='ls -l'
ll

# --- local variables: declaration, reads and reassignment ---
render() {
  local label="[render]"
  local count=0
  echo "$label $count"
  count=$((count + 1))
  echo "$label $count"
}

render

# --- a repeated `local` starts a new item: each declaration highlights only
# its own uses ---
redeclare() {
  local target=one
  echo "$target"
  local target=two
  echo "$target"
}

# --- a local can shadow a top-level variable: highlighting `GREETING` here
# highlights the local, not the one at the top of the file ---
shadow_greeting() {
  local GREETING="local greeting"
  echo "$GREETING"
}

# --- nested functions share the enclosing local ---
nested() {
  local label="outer"
  inner() {
    echo "$label"
  }
  echo "$label"
  inner
}

# --- names in strings and comments are not occurrences ---
echo "GREETING is not a variable inside a string"
# GREETING in a comment is not an occurrence either
