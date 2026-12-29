#!/usr/bin/env zsh
# Intentionally malformed: unknown option names in every supported form.

setopt not_a_real_option
unsetopt also_not_a_real_option
set -o nope
echo $options[still_not_a_real_option]
options[and_not_this_one]=on

