# Intentionally malformed script for exercising diagnostics.
#
# Expected: unknown-option diagnostics for the five option names below,
# a missing-source warning for the `source` line, an unused-local diagnostic
# on `UNUSED`, a syntax error on the bare `)`, and a missing `fi` at EOF.

setopt not_a_real_option
unsetopt also_not_a_real_option
set -o nope
echo $options[still_not_a_real_option]
options[and_not_this_one]=on

source ./does-not-exist.zsh

demo() {
  local UNUSED=1
}

echo )

if true; then
  echo hi
