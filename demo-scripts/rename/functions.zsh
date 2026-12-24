#!/usr/bin/env zsh

# Renaming render from main.zsh rewrites this definition and the call there.
render() {
  # a local is only visible in this function: renaming `label` rewrites this
  # declaration and the uses below, and nothing outside the function
  local label="[render]"
  echo "$label: $GREETING"

  # the `$GREETING` above and this one are the top-level variable from
  # config.zsh
  echo "${GREETING}!"

  # from here on a local shadows the top-level variable: renaming GREETING in
  # this block renames only this local and its use, not config.zsh
  local GREETING="shadow"
  echo "$GREETING"

  helper_render

  # nested functions share the enclosing local
  inner() {
    echo "$label/$GREETING"
  }
  inner
}

helper_render() {
  echo "[helper]"

  # this is the top-level GREETING from config.zsh: renaming it here edits
  # that declaration and every other top-level use
  echo "$GREETING"
}
