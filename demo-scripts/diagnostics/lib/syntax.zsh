#!/usr/bin/env zsh
# Intentionally malformed: missing source, unused local, and an unclosed block.

source ./does-not-exist.zsh

unused() {
  local UNUSED_LOCAL=1
}

if true; then
  echo "missing fi"
