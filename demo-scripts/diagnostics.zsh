# Intentionally malformed script for exercising syntax diagnostics.

# ERROR: malformed command, reported as a syntax error.
echo )

# MISSING: unclosed if, so the parser inserts a missing `fi` at EOF.
if true; then
  echo hi
