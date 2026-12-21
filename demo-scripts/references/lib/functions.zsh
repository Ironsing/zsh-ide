#!/usr/bin/env zsh
# Local variable, directory edge, and self-directory edge.

LIB_DIR="${0:A:h}"
for f in "$LIB_DIR"/helpers/*.zsh; do source $f; done
source ${0:A:h}/format.zsh

render() {
  echo "$GREETING"
  format_line "hello"
  helper_render
  lg
}
