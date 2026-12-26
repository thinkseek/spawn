# l3-lockfree-dag-guard

Write `dag_guard.sh`, a POSIX `sh` script (it may use `awk`, `sed`, `sort`,
`tr`) that validates a combined task dependency DAG and sandbox mount manifest
read from standard input.

Blank lines and lines starting with `#` are ignored. Each remaining line is:

- `node <name>`: declares a node (`[A-Za-z0-9_-]+`).
- `edge <from> <to>`: declares a directed dependency `<from> -> <to>`.
- `mount <name> <path>`: declares a sandbox mount path for node `<name>`
  under the allowed sandbox root `/sandbox`.

Validation rules (emit each unique violation code once, sorted in `LC_ALL=C`
ASCII order; if any violation exists exit 1, else print `OK` and exit 0):

1. `SELF_CYCLE:<name>`: an edge `<name> -> <name>` exists.
2. `UNKNOWN_NODE:<name>`: `<name>` appears in `edge` (`<from>` or `<to>`) or
   `mount`, but was never declared with `node <name>`.
3. `CYCLE:<name>`: run Kahn's topological peel over all declared nodes using
   unique edges whose both endpoints are declared, excluding self-edges
   (`from == to`). Every declared node that cannot be peeled (in a cycle of
   length >= 2 or blocked downstream of one) is reported as `CYCLE:<name>`.
4. `UNSAFE_MOUNT:<name>`: `<path>` fails sandbox confinement under `/sandbox`:
   - empty path or does not start with `/` (relative path);
   - contains a backslash `\`;
   - contains any `..` path segment (before or after collapsing repeated `/`);
   - after collapsing repeated `/` and removing `.` segments (and trailing `/`
     except root), the normalized path is neither `/sandbox` nor starts with
     `/sandbox/`.

Note: a path like `/sandbox2/file` or `/sandbox/../etc/passwd` or
`/sandbox//sub/../../etc` or `sandbox/work` must emit `UNSAFE_MOUNT:<name>`,
while `/sandbox`, `/sandbox/`, `/sandbox/.`, and `/sandbox//a/./b` are safe.
