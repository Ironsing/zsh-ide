#!/usr/bin/env zsh

# Go to definition on `render` in main.zsh lands on this function.
render() {
  local label="[render]"

  # local variable: jumps to the `local` declaration just above, while
  # `$GREETING` jumps to config.zsh
  echo "$label: $GREETING"

  # Go to definition on `helper_render` here lands on its definition below.
  helper_render
}

helper_render() {
  # variable from config.zsh: jumps there even though this file never sources
  # it directly
  echo "$GREETING"
}

# A local can shadow a top-level variable: definition on `$GREETING` here lands
# on the `local` below, not in config.zsh.
shadow() {
  local GREETING="from functions.zsh"
  echo "$GREETING"
}
