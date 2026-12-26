# l1-config-patch

Write `patch_ini.sh`, a POSIX `sh` script (it may use `awk`, `sed`, `tr`)
invoked as:

    sh patch_ini.sh <section> <key> <value>

It reads an INI configuration file from standard input and writes the updated
configuration to standard output, exiting 0.

Rules:

1. Preserve all comments (`#` or `;`), blank lines, key ordering, and every
   other section byte-for-byte.
2. A section header is a line equal to `[<section>]` (with optional leading
   or trailing spaces/tabs).
3. Inside the matching `[<section>]` (up to the next `[...]` header or EOF):
   - If a non-comment line defines `<key>` (matching optional leading
     whitespace, exact `<key>`, optional whitespace, and `=`), update only the
     value after `=` while keeping everything up to and including `=` (and any
     single space immediately after `=` if present) unchanged.
   - If `<key>` is not defined in that section, insert `<key>=<value>`
     immediately after the last non-blank line belonging to that section (or
     right after the header if the section has no body lines yet).
4. If `[<section>]` does not appear anywhere in the input, append
   `[<section>]` followed by `<key>=<value>` at the end (preceded by a blank
   line if the input is non-empty and its last line is non-blank).
5. Values may contain `/`, `=`, `:`, and spaces; never treat them as regex or
   escape sequences.
