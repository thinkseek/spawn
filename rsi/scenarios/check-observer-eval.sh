#!/bin/sh
# Check (PR #411, Codex High R4/R5/R7/R8/R9 P2): the Observer/Jev offline
# golden eval suite must replay all curated cases at 100% with the strict
# thresholds. R8 hardened the fallback controller: guarded diagnostic writes
# (P2-3), prompt INT/TERM cancellation of tracked background cargo/evaluator
# children (P2-1), and pre-mktemp traps with a PID-prefix sweep that closed
# the mktemp creation leak window (P2-2).
#
# R9 replaces the R8 PID-glob sweep and the single-PID signal forward with
# three stronger guarantees:
#   - P2-2: the private fallback root is named with a 128-bit
#     `/dev/urandom` hex nonce (`target/.check-observer-eval.$$.<32hex>`)
#     generated BEFORE any directory is created; traps are armed first and the
#     directory is then created atomically with `mkdir -m 0700`. Cleanup
#     deletes ONLY the exact assigned root — there is no glob sweep, so two
#     containers sharing one checkout and the same shell PID `$$` can never
#     delete each other's build directories (Probe J).
#   - P2-1: with job control explicitly off (`set +m`), each background child
#     is launched under `setsid` when available, so the tracked PID is also
#     the process-group leader (`PGID == PID == $!`). Cancellation sends TERM
#     to both the group (`-pid`) and the direct PID (covering the fork/exec
#     window), waits a bounded ~0.5s grace, escalates to KILL on the group
#     and PID, reaps the child, and settles the group so KILLed rustc/
#     build-script grandchildren vanish before the root is removed (Probes
#     A1/A2/B/I1/I2). A `$!`-vs-`last_bg_pid` recovery closes the
#     `&`-to-`active_child_pid=$!` assignment window.
#   - P2-3 (Rust side): `crates/spawn-eval/src/main.rs` writes every report
#     and diagnostic through non-panicking `Write` helpers, so stdout/stderr
#     redirected to `/dev/full` yields the real verdict exit code (0/1/2),
#     never the Rust panic code 101 (Probe K).
#
# R10 closes the final two High R10 P2 portability/teardown findings:
#   - P2-1: guaranteed process-group isolation no longer depends on `setsid`
#     alone (macOS / minimal Linux may lack it). Before creating
#     `$fallback_target` the controller selects an ordered portable launcher
#     `setsid` -> `python3` (`os.setsid(); os.execvp(...)`) -> `perl`
#     (`POSIX::setsid(); exec @ARGV`); with none of the three on PATH it
#     refuses the fallback with exit 2 and points at SPAWN_EVAL_BIN / a
#     prebuilt target. Each cargo and evaluator background child is launched
#     through the selected backend directly at the `case` site, so the
#     tracked `$!` is the launcher PID which becomes the isolated session/group
#     leader (PGID == PID == `$!`); `terminate_active_child` therefore ALWAYS
#     signals both the dedicated group (`-$pid`) and the direct PID with
#     bounded TERM -> ~0.5s grace -> KILL -> reap -> group settle (Probes
#     I3-python3 / I3-perl / I3-none on both dash and bash, plus the R9 I1/I2
#     setsid regression).
#   - P2-2: `cleanup_fallback_target` makes normal EXIT teardown
#     interrupt-safe and retry-safe. It first sets `trap '' INT TERM` so an
#     INT/TERM arriving while `rm -rf` runs is ignored by the controller and
#     inherited across exec by `rm`/`chmod` (SIG_IGN survives exec); it removes
#     the exact root and clears `fallback_target` ONLY once the path is
#     confirmed absent, with a `chmod -R u+rwx` + retry pass for read-only
#     trees. A Ctrl-C to the foreground group during EXIT removal can thus no
#     longer kill `rm` mid-tree and leak files (Probe L).
#
# R11 closes the four High R11 P2 findings:
#   - P2-1: launcher selection probes REAL isolation capability instead of
#     bare `command -v`. Each backend is exercised with a zero-side-effect
#     setsid call (`setsid sh -c 'exit 0'`; `python3 -I -c 'import os;
#     os.setsid()'`; `perl -MPOSIX -e 'POSIX::setsid() > 0 or exit 1'`), so a
#     broken `python3` shim (for example an unconfigured pyenv shim that exits
#     127) is rejected and the chain falls through to a working `perl`
#     (Probe I3-broken-python3, dash + bash).
#   - P2-2: every session launcher maps its own setsid/exec failure to exit 2
#     instead of leaking an uncaught Python OSError (exit 1) or a Perl `die`
#     (255/1/2). The Python launcher catches OSError around `os.setsid()`
#     and `os.execvp`, guards the diagnostic write against a closed/broken
#     stderr, and calls `sys.exit(2)`; the Perl launcher uses
#     `POSIX::setsid() > 0 or exit 2` and `exec { $ARGV[0] } @ARGV` with an
#     explicit `exit 2` after a failed exec (never `die`). At the evaluator
#     wait site a tracked status of 126/127 (the `setsid` backend failing to
#     exec the evaluator, e.g. a `#!/nonexistent/interp` shebang) is logged
#     and mapped to 2; `spawn-eval` itself only ever exits 0/1/2 (Probe M,
#     all three backends under dash + bash -> rc 2).
#   - P2-3: `cleanup_fallback_target` now verifies the exact root is gone
#     after BOTH removal attempts and returns 1 (after logging
#     `failed to remove private fallback target` and clearing
#     `fallback_target`) when it survives (immutable entry, unremovable tree,
#     or a shadowing `rm`). The normal fallback path invokes the helper
#     explicitly before `exit "$fallback_rc"` and promotes a successful
#     evaluator run (rc 0) to exit 2 when teardown fails; the EXIT trap stays
#     as a safety net (`... || true`) and its second helper call is a silent
#     no-op because the variable was cleared (Probe N).
#   - P2-4 (Rust side): `GoldenDataset::validate` makes the tier/ambiguity
#     shape invariant explicit — every Tier-2 (`jev`) case must set
#     `expected.ambiguity` and every Tier-1 (`rules`) case must omit it — and
#     `check_expectations` compares ambiguity unconditionally like
#     `wait_reason`, so an omitted Tier-2 expectation can no longer skip the
#     ambiguity assertion.
#
# R12 closes the four High R12 P2 findings in this controller:
#   - P2-1: launcher selection now proves REAL session isolation with a
#     machine-checked identity token instead of a bare zero-output exit
#     status. `read_proc_pgid` reads the controller's own PGID (field 3 after
#     the last `)` in `/proc/<pid>/stat`, with a `ps -o pgid=` fallback).
#     Each backend probe prints `probe-ok:<pid>:<pgid>` (setsid: the inner
#     `sh` inspects its own PID/PGID) or `probe-ok:<pid>:<pgid>:<sid>`
#     (python3 via `os.setsid()` + `os.getsid(0)`; perl via
#     `POSIX::setsid()`). `verify_session_probe_token` accepts the token
#     only as the sole output line of all-digit fields with pid == pgid (and
#     pid == sid), pid != the controller `$$`, and pgid != the controller's
#     own PGID. An `exit 0` setsid/python shim prints no token; an
#     `exec "$@"` passthrough leaves the child in the controller's group and
#     prints pid != pgid with pgid == the controller PGID; both are rejected
#     and the chain falls through to a genuine backend (Probes O1/O2/O3,
#     under dash and bash).
#   - P2-2: BOTH Python inline launchers (cargo build and evaluator) guard
#     every diagnostic write with `sys.stderr is not None` plus
#     `except Exception`, so a closed stderr (`2>&-` makes CPython set
#     `sys.stderr = None`) or a broken pipe can never raise AttributeError
#     past the old `(OSError, ValueError)` guard and leak exit 1; every
#     launcher failure still reaches `sys.exit(2)` (Probe P1). The evaluator
#     launch across all three backends arms a
#     `$fallback_target/.eval-exec-ready` marker that each backend creates
#     only after its setsid(2) succeeded and immediately before exec. After
#     `wait`, a 126/127 status is mapped to 2 as before; any wait status below
#     128 (including a premature launcher 0 or a mock setsid that exits 1
#     after a failed setsid(2)) while the root is still a searchable
#     directory and the marker is absent is diagnosed as an evaluator that
#     never ran and mapped to exit 2 (Probe P2). A final catch-all maps any
#     remaining launcher wait status outside the contracted evaluator codes
#     0/1/2 to exit 2 as a launcher/harness fault. This covers the bash
#     `bash <this script> 2>&-` layout, where bash opens the script file on
#     the freed fd 2 and a backgrounded python launcher inherits that
#     O_RDONLY script fd as stderr: `sys.stderr` is then not None, the
#     guarded diagnostic write fails EBADF (caught), `sys.exit(2)` runs, and
#     CPython's shutdown flush of the broken stderr can surface wait status
#     120 (R12 driver Probe P1 under bash; dash is unaffected).
#   - P2-3: the pinned/prebuilt evaluator path no longer `exec`s the binary
#     directly (a valid executable whose `#!` interpreter is missing yields a
#     shell 126/127 from the exec). It runs the binary in an `if` condition
#     (which disables `set -e` for the failing command), captures the status,
#     logs `failed to execute evaluator`, maps 126/127 to exit 2, and
#     propagates every other status unchanged (Probes Q1/Q2 under dash and
#     bash).
#   - P2-4: `cleanup_fallback_target` is fail-closed against an unsearchable
#     parent. It computes the private root's parent and accepts a removal
#     pass only when `rm` returned 0, the parent is still a searchable
#     directory (`[ -d ] && [ -x ]`), and the exact root is genuinely absent
#     (`[ ! -e ] && [ ! -L ]`). When a fallback child chmods that parent
#     to 000, both removal passes fail and the old `-e`/`-L` absence test
#     (itself failing with EACCES through the unsearchable parent) can no
#     longer fake success: the helper logs `failed to remove private fallback
#     target` once and returns 1, promoting a successful evaluator run to
#     controller exit 2 (Probe R; the probe restores the parent mode in its
#     own trap). The controller never mutates the parent's permissions.
#
# R13 closes the three High R13 P2 findings in this controller:
#   - P2-1: the session-launcher token probe now also proves the tracked `$!`
#     is the isolated leader. Each backend probe (setsid/python3/perl) is run
#     as a DIRECT backgrounded command inside the capture subshell
#     (`<probe> & _p=$!; wait "$_p"; [ rc=0 ] && printf 'expected:%s\n'
#     "$_p"`), so the capture carries both `probe-ok:<pid>:<pgid>[:<sid>]`
#     and `expected:<_p>`. `verify_session_probe_token` requires exactly one
#     of each and asserts the token leader `<pid> == <exp_pid>` in addition to
#     `pid == pgid` (and `== sid`), `pid != $$`, and a fresh PGID. A PATH
#     wrapper running `exec /usr/bin/setsid --fork --wait "$@"` makes the
#     inner probe report the FORKED child pid while `$!` is the outer waiting
#     wrapper pid, so the backend is rejected and the chain falls through to
#     python3/perl; a genuine in-place setsid keeps one PID across
#     setsid(2)+exec and matches (Probe S1, dash + bash).
#   - P2-2: the pinned (`SPAWN_EVAL_BIN`) and discovered prebuilt
#     (`target/debug/spawn-eval`) evaluator path no longer runs the binary in a
#     foreground `if` with no signal trap. It is launched as a tracked
#     background child (`pinned_pid=$!`) with INT/TERM forwarding traps armed
#     BEFORE the launch; `pinned_cancel` recovers the PID in the `&`-to-
#     assignment window via `$!`, forwards the same signal to the evaluator
#     PID, bounded-TERM/INT -> ~0.5s grace -> KILL escalation, reaps with
#     `wait`, and exits 130/143 with zero orphaned evaluator. The 126/127
#     launch-failure normalization to exit 2 (`failed to execute evaluator`)
#     is preserved, and the traps are cleared after a normal wait (Probes
#     T1/T2 for TERM and INT under dash + bash, via a SIG_DFL-resetting
#     launcher for the async INT disposition).
#   - P2-3: a new pure-POSIX `has_exec_magic <file>` rejects zero-byte and
#     non-magic executable files before execution. It requires `[ -s ]`, reads
#     the first four bytes via an absolute trusted `od` (`/usr/bin/od`,
#     `/bin/od`, then an absolute PATH-resolved `od`), and accepts ELF
#     (`7f454c46`), Mach-O/Universal magics in both byte orders, and shebang
#     scripts whose `#!` is followed by optional spaces/tabs and a CONCRETE
#     ABSOLUTE interpreter (`#!/...`). It rejects 0-byte files, `# comment`
#     text, bare `#!`/relative interpreters, `MZ`, and unknown headers. The
#     gate is enforced inside both `is_exec_file` (covers `SPAWN_EVAL_BIN`)
#     and `is_in_tree_exec_file` (covers prebuilt discovery and the fallback
#     build artifact), closing the ENOEXEC -> POSIX empty-script exit-0 hole
#     that let an empty `spawn-eval` pass without replaying cases. A
#     `#!/nonexistent/interp` file still passes the magic gate and is mapped
#     to exit 2 by the 126/127 normalizer (Probes U1..U4).
#
# R14 closes the three High R14 P2 findings in this controller:
#   - P2-1: the pinned (`SPAWN_EVAL_BIN`) and discovered prebuilt
#     (`target/debug/spawn-eval`) tail no longer launches the evaluator as a
#     POSIX asynchronous child (`"$bin" ... &`) under a non-interactive shell
#     with job control off. In that mode the shell forces SIGINT/SIGQUIT to
#     SIG_IGN in the background child at fork() (verified `/proc/<pid>/status`
#     SigIgn bit 0x2 under both dash and bash); SIG_IGN survives execve, so a
#     wrapper such as `exec sleep 60` kept SIGINT ignored and the R13
#     pinned_cancel INT forward was ignored until the ~0.5s KILL escalation.
#     `resolve_exec_helper` now selects a STRICTLY VERIFIED raw-exec helper
#     (ordered: PATH python3, PATH perl, /usr/bin/python3, /usr/bin/perl; each
#     must print exactly `exec-probe-ok`, so an exit-0/broken shim falls
#     through). When one exists the pinned/prebuilt tail replaces the
#     controller process with a FOREGROUND `exec "$helper" ...` whose inline
#     code calls Python raw `os.execv` (never `os.execvp`, so ENOEXEC is not
#     retried through /bin/sh) or Perl `exec { $t } @ARGV`; the PID chain
#     collapses controller == helper == evaluator and the default SIGINT/TERM
#     dispositions of a foreground gate run are preserved (caught handlers
#     reset to SIG_DFL across exec; only SIG_IGN persists, and no async `&`
#     installs it). Any target launch failure gets the guarded stable
#     diagnostic and `os._exit(2)`/`exit 2` (never a Python shutdown 120 or
#     a Perl die 255). The R13 tracked-background + pinned_cancel path is
#     retained verbatim and used ONLY when no helper exists (Probes V1).
#   - P2-2: a `#!` first line longer than 125 characters cannot fit safely in
#     the kernel binfmt header (BINPRM_BUF_SIZE is 128 on some kernels and
#     256 on others); Linux rejects the over-long interpreter with ENOEXEC and
#     a POSIX shell then falls back to interpreting the file as a shell script
#     whose `#!` line is a comment, exiting 0 (the truncated-shebang false
#     pass). `has_exec_magic` now rejects a shebang line whose length exceeds
#     125 BEFORE execution (the newline then lies within the first 126 bytes),
#     and the fallback `setsid` evaluator launch uses the same verified helper
#     (`setsid "$exec_helper_bin" ...` + marker + raw execv) instead of
#     `setsid sh -c '... exec "$@"'`, whose dash ENOEXEC fallback could turn
#     the failure into exit 0; the python/perl fallback evaluator launchers
#     switch `os.execvp` to raw `os.execv` and self-exit 2 via `os._exit`
#     (Probes W1/W2).
#   - P2-3: `has_exec_magic` no longer rejects an execute-only (mode 0111)
#     real ELF/Mach-O. Such a file is non-empty (the `[ -s ]` zero-byte hole
#     is still rejected first) but cannot be opened O_RDONLY by `od`/`[ -r ]`;
#     execve(2) requires only the execute bit and the kernel loads the binary
#     itself. A non-empty unreadable candidate is accepted at the magic gate
#     and validated by the real raw exec: a 0111 real ELF runs (Probes X1/X2),
#     while a 0111 0-byte file fails `[ -s ]` and 0111 garbage/corrupt content
#     fails exec with ENOEXEC/EACCES and is mapped to exit 2 (Probe X3); no
#     POSIX shell can open an unreadable 0111 file to reinterpret it.
#
# R15 closes the three High R15 P2 findings in this controller:
#   - P2-1: the `resolve_exec_helper` capability probe could accept a FORK
#     wrapper. The old probe ran `"$bin" -c 'print exec-probe-ok'` in the
#     foreground and compared captured stdout, so a PATH entry such as
#     `#!/bin/sh\n/usr/bin/python3 "$@"; exit $?` printed the expected token
#     from its forked child and was selected as the "verified" helper; the
#     later foreground `exec "$helper" ...` then ran the wrapper, which forked
#     the real interpreter and waited, breaking the controller==evaluator PID
#     collapse and the signal chain. `_eh_probe_ok` now runs each candidate
#     DIRECTLY BACKGROUNDed inside the capture subshell (`"$bin" ... &
#     _eh_p=$!; wait "$_eh_p"; [ rc=0 ] && printf 'expected:%s\n' "$_eh_p"`),
#     while the probe program prints its OWN pid (`exec-probe-ok:<os.getpid()>`
#     / `exec-probe-ok:$$`). Acceptance requires the two-line output to parse
#     strictly (exactly one token of each kind, no other lines), both pids to
#     be decimal, `<reported pid> == <tracked $!>`, and `<pid> != $$` (the
#     controller shell). A fork wrapper reports the child pid while `$!` is the
#     wrapper pid and is rejected; an exec-preserving wrapper and the genuine
#     interpreters keep one PID and are accepted (Probe Y1, dash + bash).
#     On the HELPERLESS path (`exec_helper_kind=""`, e.g. both absolute
#     interpreters masked), the R13 tracked-background `&` + `pinned_cancel`
#     machinery is DELETED: before launching, `helperless_interpreter_preflight`
#     reads a readable `#!` first line through the trusted `od` (`23 21`),
#     extracts the concrete interpreter token and requires it to be a regular
#     executable file; a missing/non-executable interpreter logs the exact
#     `failed to execute evaluator $bin (missing or non-executable interpreter
#     $_interp_bin); mapping the launch failure to exit 2` diagnostic and exits
#     2. ELF/Mach-O/non-shebang candidates pass the preflight and are left to
#     the kernel. The tail then does `trap - INT TERM` and a FOREGROUND
#     `exec "$bin" --dataset ... --min-accuracy 1.0`, preserving the controller
#     PID and SIG_DFL dispositions with no async-list SIG_IGN (Probe Y2).
#   - P2-2: `has_exec_magic` now measures the shebang first line in RAW BYTES
#     with `printf '%s' "$_hem_line" | LC_ALL=C <trusted wc> -c` (wc resolved
#     from /usr/bin/wc, /bin/wc, then an absolute PATH `wc`; an `od` token
#     count is the no-wc fallback) and rejects a line longer than 125 bytes.
#     Bash's `${#line}` counts CHARACTERS under LC_ALL=C.UTF-8, so `#!/` plus
#     100 three-byte UTF-8 characters is 103 chars but 303 bytes and slipped
#     past the old test; the kernel BINPRM buffer then rejects the header with
#     ENOEXEC and a shell retry can run the body as a comment-led script. The
#     ELF check reads 16 bytes (`od -An -tx1 -N16`) and validates the full
#     `e_ident`: magic `7f 45 4c 46`, EI_CLASS (byte 4) in {01,02}, EI_DATA
#     (byte 5) in {01,02}, EI_VERSION (byte 6) == 01, and EI_PAD bytes 9..15
#     (od tokens 10..16) all `00`; fields are checked only when present so a
#     magic-only <=4-byte prefix still reaches the launch backstop (the R14
#     W1-elf4 fixture), while the 12-byte forged text `\x7fELF\nexit 0\n`
#     (byte 4 = 0a) is rejected at the gate. Mach-O 4-byte magics are
#     unchanged (Probe Z1 under dash + bash with LC_ALL=C.UTF-8).
#   - P2-3: the pinned/prebuilt PERL branch no longer uses a bare
#     `exec { $t } @ARGV`. It now runs an embedded `-MPOSIX` fork+waitpid
#     SUPERVISOR at the controller PID. The supervisor restores SIGINT/TERM to
#     DEFAULT before `fork`; the child resets them again and raw-execs the
#     evaluator (`exec { $t } @targs or do { <stable diagnostic>;
#     POSIX::_exit(2); }`), so an execvp ENOEXEC retry through /bin/sh that
#     yields 126/127 is observed by the parent instead of leaking the raw
#     status. The parent installs INT/TERM handlers that forward the signal to
#     the forked child, retries `waitpid` on EINTR, and on a signaled child
#     resets the handlers to DEFAULT and re-raises the same signal on itself
#     (`kill $sig, $$`; fallback `exit(128+$sig)`) so the gate sees the exact
#     `-2`/130 or `-15`/143 semantics with the evaluator dead and no orphan;
#     on a normal exit it maps wait status 126/127 to exit 2 with the stable
#     `failed to execute evaluator $t (status=$rc); mapping the launch failure
#     to exit 2` wording and otherwise propagates the evaluator rc (Probe Z2).
#
# R16 closes the five High R16 P2 findings in this controller:
#   - P2-1/P2-2: the R15 single-hop `helperless_interpreter_preflight` is
#     generalized to `exec_interpreter_preflight "$bin"` and invoked BEFORE
#     BOTH the pinned Perl supervisor launch and the helperless foreground
#     exec tail (the Python raw-os.execv branch is unchanged: os.execv never
#     retries through /bin/sh and maps every exec failure to exit 2). The
#     walker follows up to BINPRM_MAX_DEPTH=4 `#!` hops with trusted
#     `od -v -An -tx1` reads; an unreadable component (0111 execute-only) is
#     admitted to the real exec, a non-shebang magic component ends the walk,
#     depth >= 4 logs `interpreter chain too deep`, and every hop validates the
#     raw first line via `_shebang_raw_line_ok` and the interpreter magic via
#     `has_exec_magic`. The first interpreter token is extracted with
#     parameter expansion only (`${_rest%%' '*}` / `${_interp%%"$tab"*}`): no
#     `set --` word splitting and no globbing, so a literal `#!/tmp/interp*`
#     path is never expanded against `/tmp/interp!`. A plain non-#! executable
#     text interpreter (`#!/tmp/plain-interpreter` body `exit 0`) fails the
#     magic check and maps to exit 2 under both the Perl-only and helperless
#     selections; a chain ending at a missing interpreter maps to exit 2 (never
#     126/127), with `_eip_fs_reason` appending the honest ENOENT/EACCES line.
#     `has_exec_magic` now reads 20 bytes and validates ELF `e_type`
#     (bytes 16..17): EI_DATA=1 accepts `02 00` (ET_EXEC) / `03 00` (ET_DYN),
#     EI_DATA=2 accepts the byte-swapped `00 02` / `00 03`, rejecting a
#     forged complete e_ident followed by `\nexit 0\n` (`0a 65`). The
#     helperless tail adds `shopt -s execfail` (bash; no-op under dash) and a
#     guarded `set +e; exec ...; rc=$?; set -e` stable diagnostic -> exit 2.
#   - P2-3: the pinned Perl supervisor blocks SIGINT/SIGTERM with
#     `POSIX::SigSet` + `POSIX::sigprocmask(SIG_BLOCK, ...)` BEFORE fork();
#     fork failure restores the mask and exits 2; the child resets both
#     handlers to DEFAULT and restores the inherited mask before
#     `exec { $t }`; the parent installs the INT/TERM forwarding closures and
#     only then restores the mask, closing the fork/handler-install signal
#     window that could kill the supervisor and orphan the evaluator.
#   - P2-4: `_eh_probe_ok` uses the strict sentinel capture
#     (`... & _eh_p=$!; wait "$_eh_p" || exit 1; printf 'expected:%sx'
#     "$_eh_p"`): the trailing `x` must be present and is stripped exactly
#     once; the capture must contain exactly one LF (a leading blank line from
#     a `printf '\n'; exec ...` shim is rejected); the two lines must have
#     exactly the `exec-probe-ok:` / `expected:` prefixes with decimal-only
#     pids; and the reported pid must equal the tracked `$!` and differ from
#     `$$`. A shim that prints both sentinel lines and exits 1 is rejected by
#     the failed wait; genuine /usr/bin/python3 and /usr/bin/perl pass.
#   - P2-5: every `od` call uses `-v` (no duplicate-row `*` collapse) and the
#     shared `_shebang_raw_line_ok` inspects the first 128 raw hex tokens up
#     to the first LF: any NUL byte rejects, more than 125 bytes before the LF
#     (or >=126 non-LF bytes with no LF in the cap) rejects the over-long
#     shebang (Linux BINPRM_BUF_SIZE=128); unreadable files and environments
#     without a trusted od are admitted to the launch backstop. This rejects
#     `#!/bin/sh` + 128 NULs, `#!/` + 125 `a` (which `-v` counting makes
#     visible), and `#!/` + 100 U+20AC (300 bytes) under LC_ALL=C.UTF-8 in
#     both outer shells, while short ELF/Mach-O/execute-only/real-ELF fixtures
#     still pass.
#
# The script NEVER changes the working directory of the caller. It evaluates
# the tree under test whose checkout is the caller's current working
# directory; every path is resolved from the physical working directory
# `pwd_real` captured with `capture_physical_dir` (which is newline-safe), so
# invoking this controller by absolute path from a different candidate
# checkout replays THAT candidate's `evals/observer/golden_cases.json` and its
# own binaries and never reads the controller checkout's fixtures.
#
# Newline-safe physical capture (R5 P2-2): command substitution strips every
# trailing newline, so `$(cd -P -- "$d" && pwd -P)` would turn a sibling
# directory named `/tmp/cand<NL>` into `/tmp/cand` and could falsely pass the
# prefix containment check. `capture_physical_dir` preserves the pwd newline
# by appending a sentinel `.` before substitution, strips that dot, removes
# exactly one pwd terminator newline, and rejects any path that still contains
# a newline. Results are assigned to `CAPTURED_DIR` / `RESOLVED_DIR` directly
# instead of being printed and re-captured.
#
# Dataset resolution:
#   - `$pwd_real/evals/observer/golden_cases.json` must be a genuine
#     non-symlink regular file whose `evals` and `evals/observer` parents are
#     non-symlink directories physically inside `$pwd_real` (R5 P2-5); a
#     symlinked fixture or fixture directory is a candidate fixture fault and
#     exits 1.
#   - When the dataset is absent the tree must first look like a Spawn
#     checkout (`is_spawn_checkout`): a bare directory such as `/tmp` or `/`
#     is a usage/harness fault (exit 2), never a baseline skip. A verified
#     pre-feature baseline (`SPAWN_BASELINE_TREE` is the tree under test and
#     `crates/spawn-eval` does not exist yet) skips with exit 0; any other
#     verified Spawn tree missing the dataset is a candidate failure (exit 1).
#
# Binary resolution, in order:
#   1. `$SPAWN_EVAL_BIN` when the variable is SET (including an explicit empty
#      value, which is rejected with exit 2; a value containing a newline is
#      rejected with exit 2). A non-empty relative value is normalized against
#      `$pwd_real` (it is never resolved through `$PATH`); it must name an
#      executable regular file or the script exits 2. There is no silent
#      fallback to another binary. An explicit pin is trusted as the gate's
#      own export and is NOT subject to the in-tree containment check.
#   2. When no explicit pin is given, the target directory is resolved
#      physically with `resolve_physical_dir` (newline-safe, fail-closed on
#      existing non-directory components per R5 P2-3) and must be contained in
#      `$pwd_real`. The default `$pwd_real/target` is resolved the same way.
#      An inherited `CARGO_TARGET_DIR` is adopted only when its physical path
#      is inside `$pwd_real`; an out-of-tree, newline-bearing, or
#      unresolvable value is diagnosed and the contained default is used when
#      available, otherwise the script exits 2.
#   3. Prebuilt candidates, each accepted only through `is_in_tree_exec_file`
#      (an executable regular file that is itself not a symlink and whose
#      newline-safe physical parent directory is inside `$pwd_real`):
#        a. `$target_dir/debug/spawn-eval`
#        b. `$target_dir/release/spawn-eval`
#        c. `$default_target/release/spawn-eval` (only when the default is contained)
#        d. `$default_target/debug/spawn-eval` (only when the default is contained)
#   4. Last resort: after the R5 P2-4 pre-build layout guard (target dir and
#      `target/debug` are non-symlink directories whose physical path is
#      contained, and no symlink/directory sits at the output path), create a
#      brand-new private in-tree root
#      `target/.check-observer-eval.$$.<128-bit-urandom-hex>` (0700; the
#      `$$` PID segment plus a 32-hex random nonce is R9 P2-2) and run
#      `CARGO_TARGET_DIR=<root> CARGO_BUILD_BUILD_DIR=<root> cargo build
#       --frozen --quiet --manifest-path "$pwd_real/Cargo.toml"
#       --target-dir <root> -p spawn-eval --bin spawn-eval`
#      (R6 P2-1: a fresh empty root means `debug/deps` cannot pre-exist as an
#      external symlink). The produced `<root>/debug/spawn-eval` must pass
#      `is_in_tree_exec_file`; it is run with the golden dataset and its exit
#      status is propagated.
#
#      Fallback lifecycle (R7 + R8 + R9 + R10): the 128-bit nonce is
#      generated from `/dev/urandom` BEFORE any directory is created (R9
#      P2-2; a short/unreadable random source is exit 2). The portable
#      pgroup launcher is selected even earlier (R10 P2-1), before the root
#      name is assigned, and a missing launcher trio is exit 2 with zero
#      directories created. The EXIT/INT/TERM traps are armed FIRST and the
#      exact root is then created atomically with `mkdir -m 0700`; there is no
#      mktemp-before-trap leak window and no glob sweep. The EXIT cleanup
#      helper removes ONLY the exact assigned `$fallback_target` and (R10
#      P2-2) ignores INT/TERM across the removal, clearing the variable only
#      after the path is confirmed gone (plus a chmod-retry pass), so the
#      helper is idempotent and a signal during `rm -rf` cannot leave a
#      half-deleted tree or re-enter teardown; a same-PID controller in a
#      sibling container sharing the checkout can never be swept. INT/TERM
#      route through `cancel_with_signal`, which recovers a PID lost in the
#      `&`-assignment window via `$!`, then calls `terminate_active_child`:
#      TERM to the isolated process group and the direct PID, a bounded
#      ~0.5s grace, KILL escalation to group/PID, `wait` reaping, and a
#      bounded group-settle before the root is removed; the controller then
#      exits with the conventional 130 (SIGINT) / 143 (SIGTERM) status. Both
#      the cargo build and the evaluator run as tracked BACKGROUND children
#      (`&` + `wait "$pid"`) launched through the selected session launcher
#      directly at the `case` site (R9 P2-1 + R10 P2-1; `set +m` first so
#      the background child is not itself a group leader and the launcher's
#      `setsid(2)` succeeds directly with `PGID == PID == $!`): a trapped
#      signal breaks the wait immediately on both dash and bash, whereas a
#      POSIX shell may defer a trapped signal until a FOREGROUND child exits
#      (R8 P2-1). Every setup command that can fail under `set -e` (creating
#      `target/`, the private root, and its 0700 chmod) is checked and mapped
#      to exit 2 (a harness fault) instead of leaking the raw command status
#      (typically 1).
#
#      All diagnostic output goes through `log_info`/`log_err` (R8 P2-3),
#      each a `printf ... || true`; a write that fails with ENOSPC (for
#      example stderr/stdout redirected to `/dev/full`) can therefore never
#      abort the controller under `set -e` before the explicit exit 2/1/0 or
#      signal status is reached. The Rust evaluator's own writers are
#      likewise non-panicking (R9 P2-3).
#
# Exit status of this controller (and the `spawn-eval` process it `exec`s,
# whose status is propagated):
#   0 - the golden suite ran and every threshold was met, OR the invocation is
#       a verified pre-feature baseline tree that predates the golden dataset
#       and is skipped.
#   1 - a Spawn candidate/checkout tree is under test but its golden dataset is
#       missing or symlinked outside the tree (a candidate verdict), OR the
#       `spawn-eval` evaluator reports a malformed candidate fixture (invalid
#       UTF-8/JSON, duplicate JSON keys, or an invalid dataset shape such as a
#       Tier-2 case missing `jev_reply`) or the thresholds were not met: a
#       candidate failure the gate records as a verdict.
#   2 - a harness/usage fault: the working directory is not a Spawn checkout and
#       no dataset exists, a path contains a newline, `SPAWN_EVAL_BIN` is set
#       empty or names a non-executable, the resolved target directory escapes
#       `$pwd_real`, the pre-build layout guard fails, a fallback setup step
#       fails (cannot create `$target_dir`, cannot read 128 random bits, cannot
#       create the private `.check-observer-eval.$$.<nonce>` root, or cannot
#       `chmod 0700` it), no working setsid/python3/perl launcher probe
#       succeeds, a fallback build failed or produced no contained executable,
#       a session launcher could not exec the evaluator (launcher status
#       126/127 mapped to 2; the python/perl launchers self-map to 2), the
#       evaluator hit an I/O error (for example a nonexistent dataset path), or
#       the private fallback target survived both teardown removal attempts
#       after a successful evaluator run (R11 P2-3).
#
# Signal cancellations in the fallback path are not folded into 0/1/2: a
# SIGINT or SIGTERM delivered to this controller while the tracked background
# cargo build or evaluator is waited on triggers the dedicated INT/TERM trap
# (`cancel_with_signal`), which stops the child and its isolated process group
# (the group is established by setsid/python3/perl per R10 P2-1; TERM then
# bounded KILL escalation), removes the exact private root (R10 P2-2 makes
# that removal ignore INT/TERM) and exits 130 / 143 respectively. The
# background-plus-`wait` structure makes the trap prompt on both dash
# (`/bin/sh`) and bash. (When the controller is itself launched as a POSIX
# asynchronous job `cmd &`, the invoking shell starts that child with
# SIGINT/SIGQUIT ignored per the shell async-list convention; a real gate runs
# this script in the foreground, where the traps arm normally. The R8/R9
# Probe B and the R10 Probe L launch the controller through a tiny
# SIG_DFL-resetting / own-process-group launcher to reproduce that foreground
# disposition explicitly.)
set -eu

# R9 P2-1: disable shell job control before any background launch. A
# non-interactive shell already runs with monitor mode off, but set it
# explicitly (and tolerate a shell that rejects the option) so a background
# `setsid ... &` child is NOT made a process-group leader by the shell. It
# therefore has PID != PGID (the controller's group) when `setsid(2)` runs,
# so setsid starts a fresh session/group with `PGID == PID == $!` and the
# cancel handler can signal the whole child group via `kill -<pid>`.
set +m 2>/dev/null || true

# R8 P2-3: every diagnostic write goes through these helpers so a failing
# write to a full stderr/stdout (for example `2>/dev/full`, which returns
# ENOSPC) can never abort the controller under `set -e` before an explicit
# `exit 2`/`exit 1`/signal status is reached. The `|| true` guards the printf
# itself; callers still control the exit status.
log_info() {
    printf '%s\n' "$*" || true
}
log_err() {
    printf '%s\n' "$*" >&2 || true
}

# A literal newline character.
nl='
'

# A literal tab character (R13 P2-3 shebang whitespace stripping).
tab='	'

# True only when `$1` contains a newline anywhere.
has_newline() {
    case "$1" in
        *"$nl"*) return 0 ;;
        *) return 1 ;;
    esac
}

# Resolve `$1` to its physical directory path and assign it to the global
# `CAPTURED_DIR`. The result is NEVER printed to stdout for `$(...)` capture:
# command substitution would strip the trailing newlines that distinguish a
# normal directory from a sibling whose name ends in a newline. The `printf .`
# sentinel keeps the `pwd -P` terminator newline inside the captured value;
# after removing the sentinel dot and exactly one terminator newline, any
# remaining newline means the directory path itself contains one and the
# capture fails closed (return 1).
#
# R6 P2-2: the capture is immune to a non-empty `CDPATH`. A bare relative
# operand such as `.` or `baseline_sub` makes POSIX `cd` search `CDPATH` and
# print the chosen destination to stdout, which (with that stdout captured)
# appends an extra path before `pwd -P` and trips the newline check, exiting
# 2 on a valid relative `SPAWN_BASELINE_TREE`. Every relative operand is
# therefore prefixed with `./` (so it is anchored to the current directory and
# contains a slash), `CDPATH` is forced empty for the `cd` builtin, and the
# `cd` stdout is redirected to /dev/null.
capture_physical_dir() {
    _cpd_arg=$1
    case "$_cpd_arg" in
        "") return 1 ;;
        /*) ;;
        *) _cpd_arg=./$_cpd_arg ;;
    esac
    _cpd_raw=$(CDPATH= cd -P -- "$_cpd_arg" >/dev/null 2>&1 && pwd -P && printf .) || return 1
    _cpd_raw=${_cpd_raw%.}
    case "$_cpd_raw" in
        *"$nl") _cpd_raw=${_cpd_raw%"$nl"} ;;
        *) return 1 ;;
    esac
    if has_newline "$_cpd_raw"; then
        return 1
    fi
    CAPTURED_DIR=$_cpd_raw
}

# Capture the physical working directory of the caller (the script never
# `cd`s in the main shell). A newline-bearing cwd is a harness fault.
if ! capture_physical_dir .; then
    # R8 P2-3: guard the `pwd` substitution too so a failing subshell cannot
    # trip `set -e` before the explicit `exit 2` below.
    log_err "check-observer-eval: cannot resolve the physical working directory, or its path contains a newline (cwd=$(pwd 2>/dev/null || true))"
    exit 2
fi
pwd_real=$CAPTURED_DIR

# R16 P2-5: raw-byte inspection of the FIRST shebang line through the trusted
# `od` reader invoked with `-v` (never let od collapse identical 16-byte rows
# to a `*` marker, which would hide a long run of identical bytes and
# under-count the line). It walks every hex byte token up to the first LF
# (`0a`): a NUL (`00`) on line 1 is rejected (a NUL defeats `IFS= read` /
# Bash variables and the kernel shebang buffer in shell-dependent ways), and
# the raw line must be at most 125 bytes (Linux BINPRM_BUF_SIZE is 128 on
# common kernels; `#!/` plus 125 bytes puts the LF at byte 129). The read is
# capped at `-N128`; if no LF appears in the first 128 bytes, more than 125
# non-LF bytes is already an over-long line. Returns 0 when line 1 is
# NUL-free and <=125 raw bytes, 1 otherwise. An unreadable file (mode 0111
# execute-only) is admitted here and validated by the real exec, matching
# `has_exec_magic`'s unreadable arm.
_shebang_raw_line_ok() {
    _srlo_file=$1
    [ -n "$_srlo_file" ] || return 1
    if [ ! -r "$_srlo_file" ]; then
        return 0
    fi
    _srlo_od=""
    for _srlo_cand in /usr/bin/od /bin/od; do
        if [ -x "$_srlo_cand" ]; then
            _srlo_od=$_srlo_cand
            break
        fi
    done
    if [ -z "$_srlo_od" ]; then
        _srlo_res=$(command -v od 2>/dev/null || true)
        case "$_srlo_res" in
            /*) [ -x "$_srlo_res" ] && _srlo_od=$_srlo_res ;;
        esac
    fi
    # No trusted reader: admit and let the launch backstop map the failure.
    [ -n "$_srlo_od" ] || return 0
    _srlo_hex=$("$_srlo_od" -v -An -tx1 -N128 -- "$_srlo_file" 2>/dev/null) || return 1
    # Word splitting of the fixed hex token stream is intentional; every token
    # is two lowercase hex digits and `-v` rules out the `*` collapse marker.
    # shellcheck disable=SC2086
    set -- $_srlo_hex
    _srlo_count=0
    _srlo_tok=""
    for _srlo_tok in "$@"; do
        case "$_srlo_tok" in
            0a)
                break
                ;;
            00)
                return 1
                ;;
        esac
        _srlo_count=$((_srlo_count + 1))
    done
    if [ "$_srlo_count" -gt 125 ]; then
        return 1
    fi
    return 0
}

# R13 P2-3: true only when `$1` is a non-empty file whose leading bytes are a
# known executable magic: an ELF/Mach-O/Universal binary, or a `#!` shebang
# whose interpreter is a CONCRETE ABSOLUTE path (`#!` followed by optional
# spaces/tabs and then `/`). A zero-byte file or a plain `# comment` text file
# passes the old `[ -f ] && [ -x ]` test, but when the shell executes it the
# kernel returns ENOEXEC and POSIX shells then interpret it as an EMPTY shell
# script and exit 0 — so an empty/corrupt `spawn-eval` could pass the observer
# gate without replaying a single case. This gate rejects those files BEFORE
# any exec. A `#!/nonexistent/interp` script still passes (its header is a
# valid absolute shebang); the later exec fails with 126/127 and is mapped to
# exit 2 by the launch-status normalizers. The first 16 bytes are read with an
# absolute `od` (fixed trusted paths first, then an absolute PATH-resolved
# `od`) and the ELF e_ident is validated; the shebang first-line length is
# measured in raw bytes via a trusted `wc` under LC_ALL=C. No
# candidate-controlled relative tool is executed.
has_exec_magic() {
    _hem_file=$1
    # Strictly non-zero size: a 0-byte executable is the ENOEXEC-empty-script
    # hole and must be rejected here.
    [ -s "$_hem_file" ] || return 1

    # R14 P2-3: an execute-only file (mode 0111, e.g. a real ELF copied with
    # `chmod 0111`) cannot be opened O_RDONLY, so the `od` reader below and
    # `[ -r ]` both fail even though execve(2) needs only the execute bit and
    # the kernel can load the binary. A non-empty unreadable candidate is
    # accepted here and validated by the REAL launch (the raw os.execv /
    # `exec { $t }` chain or the tracked launcher): a genuine 0111 ELF runs
    # (Probes X1/X2); a 0111 0-byte file was already rejected by `[ -s ]`;
    # 0111 garbage/corrupt content fails execve with ENOEXEC/EACCES and is
    # mapped to exit 2 at the launch site (Probe X3). No POSIX shell can open
    # an unreadable 0111 file to reinterpret it as an empty script either.
    if [ ! -r "$_hem_file" ]; then
        return 0
    fi

    _hem_od=""
    for _hem_cand in /usr/bin/od /bin/od; do
        if [ -x "$_hem_cand" ]; then
            _hem_od=$_hem_cand
            break
        fi
    done
    if [ -z "$_hem_od" ]; then
        # Fallback: only accept an ABSOLUTE `od` resolved through PATH so a
        # candidate-controlled directory on PATH cannot shadow the reader.
        _hem_res=$(command -v od 2>/dev/null || true)
        case "$_hem_res" in
            /*) [ -x "$_hem_res" ] && _hem_od=$_hem_res ;;
        esac
    fi
    [ -n "$_hem_od" ] || return 1

    # R15 P2-2 / R16 P2-2: read the full 20-byte ELF header, not just the
    # four-byte magic or the 16-byte e_ident. Bytes 16..17 are ELF `e_type`
    # (od tokens $17/$18) and are validated below to reject a forged complete
    # e_ident followed by text. `-v` keeps every repeated row visible. Word
    # splitting is intentional: `od -tx1` prints the byte tokens separated by
    # whitespace; `set --` addresses them positionally and `${n:-}` keeps
    # `set -u` safe for files shorter than 20 bytes.
    _hem_bytes=$("$_hem_od" -v -An -tx1 -N20 -- "$_hem_file" 2>/dev/null) || return 1
    # shellcheck disable=SC2086
    set -- $_hem_bytes
    _hem_ntok=$#
    _hem_magic=${1:-}${2:-}${3:-}${4:-}

    case "$_hem_magic" in
        # ELF (`\x7fELF`). R15 P2-2: validate the rest of `e_ident` so a
        # READABLE text file that merely starts with the four magic bytes
        # (e.g. the forged `\x7fELF\nexit 0\n`, whose byte 4 is 0x0a) is
        # rejected HERE instead of reaching an execvp ENOEXEC -> /bin/sh retry
        # that runs the body and exits 0. A genuine Linux ELF header is
        # `7f 45 4c 46 02 01 01 00 00 00 00 00 00 00 00 00` (ELF64, little
        # endian, EV_CURRENT, zero padding).
        7f454c46)
            # e_ident[EI_CLASS] is byte 4 -> od token $5: ELFCLASS32=01 /
            # ELFCLASS64=02. Validate only when the byte is present: a
            # magic-only prefix shorter than 5 bytes has no ident field and is
            # left to the real launch backstop (which maps the failure to 2).
            if [ "$_hem_ntok" -ge 5 ]; then
                case "${5:-}" in 01 | 02) ;; *) return 1 ;; esac
            fi
            # e_ident[EI_DATA] is byte 5 -> token $6: ELFDATA2LSB=01 /
            # ELFDATA2MSB=02.
            if [ "$_hem_ntok" -ge 6 ]; then
                case "${6:-}" in 01 | 02) ;; *) return 1 ;; esac
            fi
            # e_ident[EI_VERSION] is byte 6 -> token $7: EV_CURRENT=01.
            if [ "$_hem_ntok" -ge 7 ]; then
                case "${7:-}" in 01) ;; *) return 1 ;; esac
            fi
            # e_ident[EI_PAD] is bytes 9..15 -> od tokens $10..$16 and must be
            # NUL (00) padding. Every pad token PRESENT must be `00`; a complete
            # 16-byte header carries all seven. Bytes 7 (EI_OSABI) and 8
            # (EI_ABIVERSION) are intentionally unconstrained (Linux OSABI and
            # nonzero ABI versions occur in real binaries).
            if [ "$_hem_ntok" -ge 10 ]; then
                case "${10:-}" in 00) ;; *) return 1 ;; esac
            fi
            if [ "$_hem_ntok" -ge 11 ]; then
                case "${11:-}" in 00) ;; *) return 1 ;; esac
            fi
            if [ "$_hem_ntok" -ge 12 ]; then
                case "${12:-}" in 00) ;; *) return 1 ;; esac
            fi
            if [ "$_hem_ntok" -ge 13 ]; then
                case "${13:-}" in 00) ;; *) return 1 ;; esac
            fi
            if [ "$_hem_ntok" -ge 14 ]; then
                case "${14:-}" in 00) ;; *) return 1 ;; esac
            fi
            if [ "$_hem_ntok" -ge 15 ]; then
                case "${15:-}" in 00) ;; *) return 1 ;; esac
            fi
            if [ "$_hem_ntok" -ge 16 ]; then
                case "${16:-}" in 00) ;; *) return 1 ;; esac
            fi
            # R16 P2-2: validate ELF `e_type` (bytes 16..17 -> od tokens
            # $17/$18) when BOTH bytes are present (ntok >= 18). A forged
            # header that supplies a complete valid 16-byte e_ident but is
            # followed by text such as `\nexit 0\n` carries e_type bytes
            # `0a 65` and is rejected HERE instead of reaching an exec ENOEXEC
            # -> shell retry that could run the text body and exit 0. With
            # EI_DATA=01 (little-endian, token $6) the legal executable types
            # are ET_EXEC=2 (`02 00` -> concatenated tokens `0200`) and
            # ET_DYN=3 (`03 00` -> `0300`); with EI_DATA=02 (big-endian) the
            # order is reversed (`0002` / `0003`). Files shorter than 18
            # tokens (including the <=4-byte magic-only prefix) skip this and
            # reach the real launch backstop, preserving the short-prefix
            # allowance.
            if [ "$_hem_ntok" -ge 18 ]; then
                case "${6:-}" in
                    02)
                        case "${17:-}${18:-}" in
                            0002 | 0003) ;;
                            *) return 1 ;;
                        esac
                        ;;
                    *)
                        case "${17:-}${18:-}" in
                            0200 | 0300) ;;
                            *) return 1 ;;
                        esac
                        ;;
                esac
            fi
            return 0 ;;
        # Mach-O / Universal / Fat headers in both byte orders as raw bytes:
        # little-endian `cf fa ed fe` (MH_MAGIC_64), `ce fa ed fe`
        # (MH_MAGIC), and big-endian `fe ed fa cf`, `fe ed fa ce`, plus the
        # fat/universal magics `ca fe ba be` and `be ba fe ca`. The 4-byte
        # magic is the complete Mach-O identification; the extra od tokens are
        # ignored.
        cffaedfe | feedfacf | cefaedfe | feedface | cafebabe | bebafeca)
            return 0 ;;
        # A shebang begins with `#!` (`23 21`); fall through to the line check.
        2321*)
            ;;
        # Anything else (a 0-byte file is already handled; `# comment` is
        # `23 20 ..`, as are `MZ` DOS/PE headers, arbitrary text, and unknown
        # headers) is not executable content this controller may launch.
        *)
            return 1 ;;
    esac

    # Only reached when the first two bytes are `#!`. R16 P2-5: validate the
    # raw first line with the shared NUL-proof, duplicate-row-proof helper
    # BEFORE any shell `read` (a Bash variable cannot hold NUL and `read` /
    # `${#line}` disagree across dash and bash under UTF-8 locales). The
    # helper guarantees zero NUL bytes and <=125 raw bytes in line 1, so the
    # `read` below is safe and locale-independent; the old wc/character-count
    # path is removed.
    if ! _shebang_raw_line_ok "$_hem_file"; then
        return 1
    fi
    _hem_line=""
    IFS= read -r _hem_line < "$_hem_file" 2>/dev/null || true
    _hem_interp=${_hem_line#\#!}
    # Strip leading spaces and tabs (the kernel and common shebang forms allow
    # optional whitespace after `#!`).
    while [ -n "$_hem_interp" ]; do
        case "$_hem_interp" in
            ' '* | "$tab"*)
                _hem_interp=${_hem_interp#?}
                ;;
            *)
                break
                ;;
        esac
    done
    # Require a CONCRETE ABSOLUTE interpreter path. This accepts `#!/bin/sh`
    # wrapper scripts and `#!/nonexistent/interp` exec-failure probes, while
    # rejecting a bare `#!`, `#!\n`, and a relative interpreter (`#!bin/sh`).
    case "$_hem_interp" in
        /*) return 0 ;;
        *) return 1 ;;
    esac
}

# True only when `$1` is a regular file with the execute bit set AND its
# leading bytes pass `has_exec_magic` (R13 P2-3). A plain `[ -x "$1" ]` also
# accepts searchable directories, and a bare command name is resolved through
# `$PATH`; this helper pins every candidate to a concrete file path and rejects
# zero-byte / non-magic ENOEXEC files that POSIX shells would silently run as
# an empty script exiting 0.
is_exec_file() {
    [ -f "$1" ] && [ -x "$1" ] && has_exec_magic "$1"
}

# R16 P2-1/P2-2: recursive, NON-GLOBBING `#!` preflight invoked BEFORE BOTH
# the pinned Perl supervisor launch and the helperless foreground `exec` tail.
# The Python raw-os.execv branch is intentionally NOT preflighted: os.execv
# never retries through /bin/sh and its inline launcher maps every target exec
# failure to exit 2 with the stable diagnostic. Starting from `$1` (the
# evaluator `$bin`), walk up to BINPRM_MAX_DEPTH=4 `#!` hops as the kernel
# binfmt chain can:
#   - an unreadable component (mode 0111 execute-only) is admitted and left to
#     the real exec (execve needs only the execute bit; the kernel loads it);
#   - the first two trusted-od bytes must be `23 21`; a non-shebang component
#     (ELF/Mach-O) ends the walk (the entry passed has_exec_magic at pin
#     validation and every intermediate interpreter is magic-checked below);
#   - depth >= 4 when another shebang is reached is the stable chain-too-deep
#     failure;
#   - `_shebang_raw_line_ok` rejects NUL-bearing or >125-raw-byte first lines;
#   - the first interpreter token is extracted with parameter expansion ONLY
#     (`${_rest%%' '*}` then `${_interp_bin%%"$tab"*}`), never `set --` /
#     word splitting, so literal `*`, `?`, `[` in an interpreter path are
#     never pathname-expanded (`#!/tmp/interp*` names the literal file
#     `/tmp/interp*`, not a glob match such as `/tmp/interp!`);
#   - the token must be an absolute, regular, executable file whose readable
#     magic passes `has_exec_magic` (so `/tmp/plain-interpreter`, a plain
#     executable text file with no `#!`/ELF magic, is rejected).
# Every rejection logs the prescribed stable
# `failed to execute evaluator $_orig (...); mapping the launch failure to
# exit 2` line and returns 1; the caller exits 2. `_eip_fs_reason` appends the
# honest ENOENT/EACCES filesystem reason so the diagnostic keeps the kernel
# exec error detail after the failure point moved ahead of launch.
exec_interpreter_preflight() {
    _eip_orig=$1
    [ -n "$_eip_orig" ] || return 1

    _eip_od=""
    for _eip_cand in /usr/bin/od /bin/od; do
        if [ -x "$_eip_cand" ]; then
            _eip_od=$_eip_cand
            break
        fi
    done
    if [ -z "$_eip_od" ]; then
        _eip_res=$(command -v od 2>/dev/null || true)
        case "$_eip_res" in
            /*) [ -x "$_eip_res" ] && _eip_od=$_eip_res ;;
        esac
    fi
    # No trusted reader: do not block the launch; the raw exec plus the
    # launch-status mapping remains the backstop (the pin magic gate already
    # fails closed when IT cannot resolve od).
    [ -n "$_eip_od" ] || return 0

    _eip_depth=0
    _eip_cur=$_eip_orig
    while :; do
        if [ ! -r "$_eip_cur" ]; then
            return 0
        fi
        _eip_hdr=$("$_eip_od" -v -An -tx1 -N2 -- "$_eip_cur" 2>/dev/null) || return 0
        # shellcheck disable=SC2086
        set -- $_eip_hdr
        if [ "${1:-}" != 23 ] || [ "${2:-}" != 21 ]; then
            # Not a shebang (`#!`). For a readable ELF whose first two bytes
            # are 7f 45, R17 P2-2 fully validates the ELF header and PT_INTERP
            # before the launch path can reach dash's exec builtin and leak
            # 127 or retry ENOEXEC through /bin/sh. This covers both the
            # top-level evaluator entry and a terminal `#!` target that is
            # itself an ELF. Mach-O and any other magic are admitted to the
            # kernel exec backstop; an unreadable component already returned
            # 0 at the top of the loop (the 0111 execute-only allowance).
            if [ "${1:-}" = 7f ] && [ "${2:-}" = 45 ]; then
                if _eip_elf_check "$_eip_cur" "$_eip_orig" "$_eip_od"; then
                    return 0
                fi
                return 1
            fi
            # The entry already passed has_exec_magic and each advanced
            # interpreter was magic-checked before the hop.
            return 0
        fi
        if [ "$_eip_depth" -ge 4 ]; then
            log_err "check-observer-eval: failed to execute evaluator $_eip_orig (interpreter chain too deep at $_eip_cur); mapping the launch failure to exit 2"
            return 1
        fi
        if ! _shebang_raw_line_ok "$_eip_cur"; then
            log_err "check-observer-eval: failed to execute evaluator $_eip_orig (invalid or overlong shebang in $_eip_cur); mapping the launch failure to exit 2"
            return 1
        fi
        _eip_line=""
        IFS= read -r _eip_line < "$_eip_cur" 2>/dev/null || true
        _eip_rest=${_eip_line#\#!}
        # Strip leading spaces and tabs (same rule as has_exec_magic).
        while [ -n "$_eip_rest" ]; do
            case "$_eip_rest" in
                ' '* | "$tab"*)
                    _eip_rest=${_eip_rest#?}
                    ;;
                *)
                    break
                    ;;
            esac
        done
        # The interpreter is the first whitespace-delimited token, extracted by
        # parameter expansion only: no word splitting and no pathname expansion,
        # so glob metacharacters in the path stay literal.
        _eip_interp=${_eip_rest%%' '*}
        _eip_interp=${_eip_interp%%"$tab"*}

        case "$_eip_interp" in
            /*) ;;
            *)
                log_err "check-observer-eval: failed to execute evaluator $_eip_orig (missing or non-executable interpreter $_eip_interp); mapping the launch failure to exit 2"
                return 1
                ;;
        esac
        if [ ! -f "$_eip_interp" ] || [ ! -x "$_eip_interp" ]; then
            log_err "check-observer-eval: failed to execute evaluator $_eip_orig (missing or non-executable interpreter $_eip_interp); mapping the launch failure to exit 2"
            _eip_fs_reason "$_eip_interp"
            return 1
        fi
        if [ -r "$_eip_interp" ] && ! has_exec_magic "$_eip_interp"; then
            log_err "check-observer-eval: failed to execute evaluator $_eip_orig (missing or non-executable interpreter $_eip_interp); mapping the launch failure to exit 2"
            return 1
        fi
        _eip_cur=$_eip_interp
        _eip_depth=$((_eip_depth + 1))
    done
}

# Emit the honest filesystem errno-class reason for an interpreter path that
# failed the regular/executable check. Pure filesystem tests only; nothing is
# executed. This preserves the ENOENT/EACCES detail the kernel exec path used
# to report after the recursive preflight moved the failure point earlier.
_eip_fs_reason() {
    _efr_p=$1
    if [ -L "$_efr_p" ] && [ ! -e "$_efr_p" ]; then
        log_err "check-observer-eval: interpreter $_efr_p: No such file or directory (dangling symlink)"
    elif [ ! -e "$_efr_p" ]; then
        log_err "check-observer-eval: interpreter $_efr_p: No such file or directory"
    elif [ -d "$_efr_p" ]; then
        log_err "check-observer-eval: interpreter $_efr_p: Is a directory"
    elif [ ! -x "$_efr_p" ]; then
        log_err "check-observer-eval: interpreter $_efr_p: Permission denied"
    fi
}

# R17 P2-2: decode an unsigned integer from two-hex-digit `od -tx1` tokens in
# file order. `$1` is the byte order (`le`: first token is the least
# significant byte, as on x86-64; `be`: first token is the most significant);
# the remaining arguments are the tokens. Only POSIX `$(( ))` arithmetic is
# used (works in both dash and bash); callers range-check the result so a
# 64-bit overflow that wraps to a negative value is rejected as absurd.
_eip_dec_hex() {
    _ed_endian=$1
    shift
    _ed_v=0
    if [ "$_ed_endian" = le ]; then
        _ed_shift=1
        for _ed_tok in "$@"; do
            _ed_v=$(( _ed_v + (0x$_ed_tok) * _ed_shift ))
            _ed_shift=$(( _ed_shift * 256 ))
        done
    else
        for _ed_tok in "$@"; do
            _ed_v=$(( _ed_v * 256 + (0x$_ed_tok) ))
        done
    fi
    printf '%s' "$_ed_v"
}

# R17 P2-2: validate a READABLE ELF image's header and its PT_INTERP program
# header with trusted `od -v -An -tx1` bytes and pure POSIX arithmetic, so a
# patched/truncated ELF whose PT_INTERP names a missing or non-executable
# loader is rejected HERE (stable diagnostic + caller exit 2) instead of
# reaching dash's exec builtin and leaking 127 or triggering the ENOEXEC ->
# /bin/sh retry that can turn a bad image into an empty-script exit 0.
# Returns 0 when the component is acceptable to hand to the kernel exec:
#   - not a real ELF (Mach-O / other magic) -> kernel decides;
#   - a structurally valid ELF with e_phnum == 0 or no PT_INTERP (static);
#   - a PT_INTERP naming an existing regular executable whose readable magic
#     passes has_exec_magic (the real /lib64/ld-linux-x86-64.so.2 case).
# Returns 1 after logging the prescribed stable line for any malformed header,
# absurd offset/count, short table read, or bad PT_INTERP. `$_eci_orig` is the
# top-level evaluator path used in the diagnostic; `$_eci_cur` is the ELF
# component currently reached by the preflight walk (entry or a #! target).
# The caller guarantees `$_eci_cur` is readable (the 0111 execute-only arm
# returns early), so an od read failure here is a genuine corruption.
_eip_elf_check() {
    _eci_cur=$1
    _eci_orig=$2
    _eci_od=$3
    [ -n "$_eci_cur" ] && [ -n "$_eci_orig" ] && [ -n "$_eci_od" ] || return 1

    _eci_diag() {
        log_err "check-observer-eval: failed to execute evaluator $_eci_orig ($1); mapping the launch failure to exit 2"
    }

    # R17 P2-2 robustness: measure the file size with a TRUSTED absolute wc
    # (fixed paths first, then an absolute PATH resolution), never a bare
    # `wc` looked up on the candidate-controlled PATH. The retained R12 O3
    # harness drives the controller with a whitelisted PATH that symlinks od
    # but not wc; the bare lookup failed and the size normalized to 0, which
    # falsely rejected the valid /bin/sh ELF (dash, e_phoff=64) as
    # "absurd". `wc -c` with the file on stdin prints only the count. When no
    # trusted wc exists the size stays unknown and the exact-token program
    # header read below is the authoritative bounds check (a table read past
    # EOF returns fewer tokens and is rejected).
    _eci_wc=""
    for _eci_wc_cand in /usr/bin/wc /bin/wc; do
        if [ -x "$_eci_wc_cand" ]; then
            _eci_wc=$_eci_wc_cand
            break
        fi
    done
    if [ -z "$_eci_wc" ]; then
        _eci_wc_res=$(command -v wc 2>/dev/null || true)
        case "$_eci_wc_res" in
            /*) [ -x "$_eci_wc_res" ] && _eci_wc=$_eci_wc_res ;;
        esac
    fi
    _eci_size=""
    if [ -n "$_eci_wc" ]; then
        _eci_size=$("$_eci_wc" -c < "$_eci_cur" 2>/dev/null) || _eci_size=""
        case "$_eci_size" in '' | *[!0-9]*) _eci_size="" ;; esac
    fi

    _eci_hdr=$("$_eci_od" -v -An -tx1 -N64 -- "$_eci_cur" 2>/dev/null) || {
        _eci_diag "cannot read ELF header of $_eci_cur"
        return 1
    }
    # shellcheck disable=SC2086
    set -- $_eci_hdr
    _eci_ntok=$#
    if [ "${1:-}" != 7f ] || [ "${2:-}" != 45 ] || [ "${3:-}" != 4c ] || [ "${4:-}" != 46 ]; then
        # First two bytes were 7f 45 but the full magic is not ELF (or the
        # read was short): not an ELF image; leave it to the kernel exec.
        return 0
    fi
    _eci_class=${5:-}
    _eci_data=${6:-}
    case "$_eci_class" in
        01)
            # EI_CLASS=1 -> ELF32; the fixed header is 52 bytes and the
            # fields below need tokens through position 46.
            if [ "$_eci_ntok" -lt 52 ]; then
                _eci_diag "truncated ELF32 header ($_eci_ntok header bytes) in $_eci_cur"
                return 1
            fi
            _eci_hdrsz=52
            ;;
        02)
            # EI_CLASS=2 -> ELF64; the fixed header is 64 bytes and the
            # fields below need tokens through position 58.
            if [ "$_eci_ntok" -lt 64 ]; then
                _eci_diag "truncated ELF64 header ($_eci_ntok header bytes) in $_eci_cur"
                return 1
            fi
            _eci_hdrsz=64
            ;;
        *)
            _eci_diag "unsupported EI_CLASS=$_eci_class in $_eci_cur"
            return 1
            ;;
    esac
    case "$_eci_data" in
        01) _eci_endian=le ;;
        02) _eci_endian=be ;;
        *)
            _eci_diag "unsupported EI_DATA=$_eci_data in $_eci_cur"
            return 1
            ;;
    esac

    if [ "$_eci_class" = 01 ]; then
        # ELF32 field offsets (byte offset -> 1-based od token position):
        # e_phoff   4 bytes @28 -> tokens 29..32
        # e_phentsize 2 bytes @42 -> tokens 43..44
        # e_phnum   2 bytes @44 -> tokens 45..46
        _eci_phoff=$(_eip_dec_hex "$_eci_endian" "${29}" "${30}" "${31}" "${32}")
        _eci_phentsz=$(_eip_dec_hex "$_eci_endian" "${43}" "${44}")
        _eci_phnum=$(_eip_dec_hex "$_eci_endian" "${45}" "${46}")
        _eci_minent=32
    else
        # ELF64 field offsets:
        # e_phoff   8 bytes @32 -> tokens 33..40
        # e_phentsize 2 bytes @54 -> tokens 55..56
        # e_phnum   2 bytes @56 -> tokens 57..58
        _eci_phoff=$(_eip_dec_hex "$_eci_endian" "${33}" "${34}" "${35}" "${36}" "${37}" "${38}" "${39}" "${40}")
        _eci_phentsz=$(_eip_dec_hex "$_eci_endian" "${55}" "${56}")
        _eci_phnum=$(_eip_dec_hex "$_eci_endian" "${57}" "${58}")
        _eci_minent=56
    fi
    # Decoded fields must be plain non-negative decimals; arithmetic overflow
    # wraps to a negative value (which the digit-only case rejects).
    case "$_eci_phoff" in '' | *[!0-9]*) _eci_diag "invalid e_phoff=$_eci_phoff in $_eci_cur"; return 1 ;; esac
    case "$_eci_phentsz" in '' | *[!0-9]*) _eci_diag "invalid e_phentsize=$_eci_phentsz in $_eci_cur"; return 1 ;; esac
    case "$_eci_phnum" in '' | *[!0-9]*) _eci_diag "invalid e_phnum=$_eci_phnum in $_eci_cur"; return 1 ;; esac

    # e_phnum == 0: no program headers (a valid static/relocatable image);
    # there is no PT_INTERP to validate.
    [ "$_eci_phnum" = 0 ] && return 0

    if [ "$_eci_phentsz" -lt "$_eci_minent" ]; then
        _eci_diag "invalid e_phentsize=$_eci_phentsz for ELF$_eci_class (need >=$_eci_minent) in $_eci_cur"
        return 1
    fi
    if [ "$_eci_phnum" -gt 1024 ]; then
        _eci_diag "absurd e_phnum=$_eci_phnum (>1024) in $_eci_cur"
        return 1
    fi
    if [ "$_eci_phoff" -lt "$_eci_hdrsz" ] \
        || { [ -n "$_eci_size" ] && [ "$_eci_phoff" -gt "$_eci_size" ]; }; then
        _eci_diag "absurd e_phoff=$_eci_phoff (file size ${_eci_size:-unknown}) in $_eci_cur"
        return 1
    fi
    _eci_phtbytes=$(( _eci_phnum * _eci_phentsz ))
    _eci_pht_end=$(( _eci_phoff + _eci_phtbytes ))
    if [ "$_eci_phtbytes" -le 0 ] \
        || { [ -n "$_eci_size" ] && [ "$_eci_pht_end" -gt "$_eci_size" ]; }; then
        _eci_diag "program header table out of bounds (off=$_eci_phoff bytes=$_eci_phtbytes size=${_eci_size:-unknown}) in $_eci_cur"
        return 1
    fi

    # Read the WHOLE program header table in one od call and verify the exact
    # byte/token count before scanning (the task-prescribed read).
    _eci_pht=$("$_eci_od" -v -An -tx1 -j "$_eci_phoff" -N "$_eci_phtbytes" -- "$_eci_cur" 2>/dev/null) || {
        _eci_diag "cannot read program header table of $_eci_cur"
        return 1
    }
    # shellcheck disable=SC2086
    set -- $_eci_pht
    if [ "$#" -ne "$_eci_phtbytes" ]; then
        _eci_diag "short program header table read ($# tokens, want $_eci_phtbytes) in $_eci_cur"
        return 1
    fi

    # Stream the table tokens with a byte position and a per-phdr relative
    # offset (modulo e_phentsize, which may exceed the native struct size due
    # to padding). Accumulate the fixed field ranges of each phdr and decode
    # them at the phdr boundary. p_type is at relative +0 (4 bytes);
    # p_offset/p_filesz are 4/4 bytes at +4/+16 for ELF32 and 8/8 bytes at
    # +8/+32 for ELF64. p_type == 3 is PT_INTERP in both endians.
    _eci_pos=0
    _eci_type_toks=""
    _eci_off_toks=""
    _eci_fs_toks=""
    for _eci_tok in $_eci_pht; do
        _eci_rel=$(( _eci_pos % _eci_phentsz ))
        if [ "$_eci_class" = 01 ]; then
            case "$_eci_rel" in
                0|1|2|3) _eci_type_toks="$_eci_type_toks $_eci_tok" ;;
                4|5|6|7) _eci_off_toks="$_eci_off_toks $_eci_tok" ;;
                16|17|18|19) _eci_fs_toks="$_eci_fs_toks $_eci_tok" ;;
            esac
        else
            case "$_eci_rel" in
                0|1|2|3) _eci_type_toks="$_eci_type_toks $_eci_tok" ;;
                8|9|10|11|12|13|14|15) _eci_off_toks="$_eci_off_toks $_eci_tok" ;;
                32|33|34|35|36|37|38|39) _eci_fs_toks="$_eci_fs_toks $_eci_tok" ;;
            esac
        fi
        if [ "$_eci_rel" -eq "$(( _eci_phentsz - 1 ))" ]; then
            _eci_ptype=$(_eip_dec_hex "$_eci_endian" $_eci_type_toks)
            if [ "$_eci_ptype" = 3 ]; then
                _eci_poff=$(_eip_dec_hex "$_eci_endian" $_eci_off_toks)
                _eci_pfs=$(_eip_dec_hex "$_eci_endian" $_eci_fs_toks)
                case "$_eci_pfs" in '' | *[!0-9]*)
                    _eci_diag "invalid PT_INTERP p_filesz=$_eci_pfs in $_eci_cur"
                    return 1
                    ;;
                esac
                if [ "$_eci_pfs" -lt 2 ] || [ "$_eci_pfs" -gt 4096 ]; then
                    _eci_diag "invalid PT_INTERP p_filesz=$_eci_pfs (need 2..4096) in $_eci_cur"
                    return 1
                fi
                _eci_ip=$("$_eci_od" -v -An -tx1 -j "$_eci_poff" -N "$_eci_pfs" -- "$_eci_cur" 2>/dev/null) || {
                    _eci_diag "cannot read PT_INTERP bytes of $_eci_cur"
                    return 1
                }
                # shellcheck disable=SC2086
                set -- $_eci_ip
                if [ "$#" -ne "$_eci_pfs" ]; then
                    _eci_diag "short PT_INTERP read ($# tokens, want $_eci_pfs) in $_eci_cur"
                    return 1
                fi
                # Reconstruct the NUL-terminated path up to the first NUL as
                # octal escapes handed to `printf %b`: every byte is encoded,
                # so there is no globbing and spaces/metacharacters are safe.
                # The full p_filesz read must end in NUL (the kernel requires
                # the interpreter string to be NUL-terminated).
                #
                # R18 P2-2: do NOT break at the first `00`. The loop walks
                # every one of the p_filesz tokens so `_eci_last_tok` is ALWAYS
                # the true final (p_filesz-th) byte of the segment; the check
                # below therefore validates the actual last byte rather than the
                # first terminator. `_eci_seen_nul` records that a NUL was
                # encountered; octal escapes are accumulated only for the bytes
                # BEFORE that first NUL (the decoded interpreter path). Bytes
                # after the first NUL are still iterated (and their final token
                # is what `_eci_last_tok` captures) but never encoded.
                _eci_last_tok=""
                _eci_octesc=""
                _eci_seen_nul=0
                for _eci_it in $_eci_ip; do
                    _eci_last_tok=$_eci_it
                    if [ "$_eci_it" = 00 ]; then
                        _eci_seen_nul=1
                        continue
                    fi
                    if [ "$_eci_seen_nul" = 0 ]; then
                        _eci_dec=$(( 0x$_eci_it ))
                        _eci_oct=$(printf '%03o' "$_eci_dec")
                        # R21 P2 (Codex High R21, macOS /bin/ksh audit): emit
                        # the POSIX `\0ddd` octal form with the literal leading
                        # `0` after the backslash. Under ksh93's `printf %b`
                        # the bare `\ddd` escape (the `_eci_oct` three-digit
                        # value alone) is left as literal escape text, so the
                        # reconstructed PT_INTERP path never matches a real
                        # loader and the ELF preflight fails on macOS. The
                        # `\0` prefix is also accepted by dash/bash and GNU
                        # printf, decoding to the identical byte (verified for
                        # ordinary paths and trailing-LF interpreter names).
                        _eci_octesc="${_eci_octesc}\\0${_eci_oct}"
                    fi
                done
                if [ "$_eci_last_tok" != 00 ]; then
                    _eci_diag "PT_INTERP path in $_eci_cur is not NUL-terminated within p_filesz=$_eci_pfs"
                    return 1
                fi
                # R18 P2-1: append a literal `x` sentinel to the `printf %b`
                # output so command substitution can never strip a trailing LF
                # that is itself a byte of the decoded interpreter path. A
                # PT_INTERP such as `/tmp/ld.so\n\0` names a loader whose
                # filename ends in a newline; without the sentinel the trailing
                # LF is eaten by `$(...)` and the preflight would stat the wrong
                # path (the no-LF sibling), desynchronizing from the kernel
                # exec. The sentinel is removed only from the final position.
                _eci_interp=$(printf '%bx' "$_eci_octesc" 2>/dev/null) || _eci_interp=""
                case "$_eci_interp" in
                    *x) _eci_interp=${_eci_interp%x} ;;
                    *) _eci_interp="" ;;
                esac
                case "$_eci_interp" in
                    /*) ;;
                    *)
                        _eci_diag "missing or non-executable ELF interpreter $_eci_interp"
                        return 1
                        ;;
                esac
                if [ ! -f "$_eci_interp" ] || [ ! -x "$_eci_interp" ]; then
                    _eci_diag "missing or non-executable ELF interpreter $_eci_interp"
                    return 1
                fi
                if [ -r "$_eci_interp" ] && ! has_exec_magic "$_eci_interp"; then
                    _eci_diag "missing or non-executable ELF interpreter $_eci_interp"
                    return 1
                fi
                # The PT_INTERP is sound; the kernel exec of this ELF will
                # load the verified loader.
                return 0
            fi
            _eci_type_toks=""
            _eci_off_toks=""
            _eci_fs_toks=""
        fi
        _eci_pos=$(( _eci_pos + 1 ))
    done
    # Scanned every phdr with no PT_INTERP: a static/no-interpreter ELF.
    return 0
}

# R14 P2-1/P2-2: select a STRICTLY VERIFIED raw-exec helper used by the
# pinned/prebuilt foreground tail and by the `setsid` fallback evaluator launch.
# The helper replaces the controller/launcher process with the evaluator through
# the raw execve family (Python `os.execv` / Perl `exec { $t }`) so an ENOEXEC
# target is never silently retried through a POSIX shell that could turn a bad
# or over-long shebang into an empty-script exit 0, and so the evaluator keeps
# the controller's exact PID and the normal foreground signal dispositions.
# Candidates are tried in the prescribed order. R15 P2-1: each candidate is
# run as a DIRECT backgrounded command inside the capture subshell
# (`"$bin" <probe> & _eh_p=$!; wait "$_eh_p"`), and on a zero wait status the
# capture appends `expected:<_eh_p>` — the PID of the backgrounded candidate
# as seen by THIS shell. The probe program itself prints its OWN pid as
# `exec-probe-ok:<pid>` (`os.getpid()` for python3, `$$` for perl). The captured
# two-line output must parse strictly (exactly one `exec-probe-ok:` token and
# one `expected:` token, decimal, no other lines) AND the reported probe pid
# must equal the tracked `$!` AND differ from the controller shell's `$$`.
# A genuine interpreter keeps one PID across fork+exec; an exec-preserving
# wrapper (`exec /usr/bin/python3 "$@"`) also collapses to one PID and is
# accepted. A FORK wrapper (`/usr/bin/python3 "$@"; exit $?`) backgrounds the
# WRAPPER (`$!` = wrapper pid) while the probe prints the forked child's pid,
# so the equality fails and the chain falls through to the next candidate —
# including the two absolute trusted paths that cover a hostile/minimal PATH
# whose `python3`/`perl` entries are shims while the system interpreters are
# intact. A broken shim that exits 127, an exit-0 fake that prints nothing, or
# a wrapper that emits extra text also fails. On success the globals
# `exec_helper_kind` (`python3`|`perl`) and `exec_helper_bin` are set;
# otherwise both stay empty and the pinned tail uses the R15 helperless
# interpreter-preflight + foreground direct-`exec` path.
exec_helper_kind=""
exec_helper_bin=""
_eh_probe_ok() {
    _eh_kind=$1
    _eh_bin=$2
    [ -n "$_eh_bin" ] || return 1
    case "$_eh_bin" in
        /*) [ -x "$_eh_bin" ] || return 1 ;;
    esac
    # R21 P2 (Codex High R21; proactive audit of macOS /bin/ksh = ksh93):
    # byte-exact, NUL-proof probe verification. The candidate probe is
    # backgrounded directly and its OWN stdout (the `exec-probe-ok:<pid>\n`
    # line) is concatenated, in strict stream order, with a binary NUL frame
    # record `\000<rc>:<pid>` emitted only AFTER `wait` reaps the probe, and
    # the whole group is piped through a TRUSTED absolute `od -v -An -tx1`
    # (the `-v` defeats duplicate-row `*` collapse) inside ONE command
    # substitution (`_eh_raw`). The previous nested `3>&1`/`4>&1` capture
    # layout routed the od hex over outer FD4 into `_eh_cap` and the
    # `rc:pid` meta over FD3 as a trailing `META=` line; under ksh93 virtual
    # subshells nested as `$( ... $( ... ) ... )` the outer FD4 was swallowed
    # and the capture came back empty, rejecting genuine /usr/bin/python3 and
    # /usr/bin/perl. The raw od tokens are now parsed in pure POSIX shell:
    # every token must be exactly two hex digits; exactly one `00` token (the
    # frame NUL) may occur; tokens before it concatenate to the probe payload
    # hex and must equal the normalized od of
    # `printf 'exec-probe-ok:<pid>\n'` for the tracked PID; tokens after it
    # decode the decimal `rc:pid` frame (only `30..39` digits and `3a` colon
    # are accepted). A NUL inside the probe output (a spoof), an extra LF or
    # any extra output, a second NUL, a non-zero wait, a decimal malformation,
    # or a PID mismatch all fail under dash, bash, and ksh. The normalizer is
    # NESTED so the retained extracted-probe unit harness (awk from
    # `^_eh_probe_ok()` to the first column-0 `}`) captures a self-contained
    # function.
    # R18 P2-3: the hex normalizer is now a PURE POSIX shell function that
    # takes the raw od text as `$1` and spawns ZERO external commands (in
    # particular no bare `tr`). The previous implementation piped its input
    # into a nested `tr 'A-F' 'a-f'` resolved on the candidate-controlled
    # PATH: a `tr` shim that printed a constant (e.g. `aa`) made BOTH the
    # actual payload and the expected hex normalize to the same constant, so
    # the exact byte comparison accepted a silent exit-0 fake interpreter.
    # Characters are validated BEFORE `set -- $1` so glob metacharacters
    # (`* ? [`) or non-hex bytes can never reach word splitting / pathname
    # expansion; the allowed set is hex digits plus the od whitespace
    # (space/tab/newline, with `$tab`/`$nl` expanded inside the quoted bracket
    # members). Every whitespace-separated token must be exactly two hex
    # digits; uppercase nibbles are lowercased with parameter expansion only.
    _eh_norm_hex() {
        case "$1" in
            *[!0-9a-fA-F" $tab$nl"]*) return 1 ;;
        esac
        _enh_out=""
        # shellcheck disable=SC2086
        set -- $1
        for _enh_tok in "$@"; do
            case "$_enh_tok" in
                [0-9a-f][0-9a-f])
                    _enh_out=${_enh_out}${_enh_tok}
                    ;;
                [0-9a-fA-F][0-9a-fA-F])
                    _enh_hi=${_enh_tok%?}
                    _enh_lo=${_enh_tok#?}
                    case "$_enh_hi" in
                        A) _enh_hi=a ;; B) _enh_hi=b ;; C) _enh_hi=c ;;
                        D) _enh_hi=d ;; E) _enh_hi=e ;; F) _enh_hi=f ;;
                    esac
                    case "$_enh_lo" in
                        A) _enh_lo=a ;; B) _enh_lo=b ;; C) _enh_lo=c ;;
                        D) _enh_lo=d ;; E) _enh_lo=e ;; F) _enh_lo=f ;;
                    esac
                    _enh_out=${_enh_out}${_enh_hi}${_enh_lo}
                    ;;
                *)
                    return 1
                    ;;
            esac
        done
        printf '%s' "$_enh_out"
    }
    _eh_od=""
    for _eh_cand in /usr/bin/od /bin/od; do
        if [ -x "$_eh_cand" ]; then
            _eh_od=$_eh_cand
            break
        fi
    done
    if [ -z "$_eh_od" ]; then
        _eh_od_res=$(command -v od 2>/dev/null || true)
        case "$_eh_od_res" in
            /*) [ -x "$_eh_od_res" ] && _eh_od=$_eh_od_res ;;
        esac
    fi
    [ -n "$_eh_od" ] || return 1

    _eh_raw=$(
        {
            if [ "$_eh_kind" = python3 ]; then
                "$_eh_bin" -I -c 'import os; print("exec-probe-ok:%d" % os.getpid())' 2>/dev/null &
            elif [ "$_eh_kind" = perl ]; then
                "$_eh_bin" -e 'print "exec-probe-ok:$$\n"' 2>/dev/null &
            else
                exit 3
            fi
            _eh_p=$!
            _eh_rc=0
            wait "$_eh_p" || _eh_rc=$?
            printf '\000%s:%s' "$_eh_rc" "$_eh_p"
        } | "$_eh_od" -v -An -tx1 2>/dev/null
    ) || return 1

    case "$_eh_raw" in
        *[!0-9a-fA-F" $tab$nl"]*) return 1 ;;
    esac
    _eh_got_hex=""
    _eh_meta_val=""
    _eh_nul_seen=0
    # shellcheck disable=SC2086
    set -- $_eh_raw
    for _eh_tok in "$@"; do
        case "$_eh_tok" in
            [0-9a-fA-F][0-9a-fA-F])
                _eh_hi=${_eh_tok%?}; _eh_lo=${_eh_tok#?}
                case "$_eh_hi" in A) _eh_hi=a;; B) _eh_hi=b;; C) _eh_hi=c;; D) _eh_hi=d;; E) _eh_hi=e;; F) _eh_hi=f;; esac
                case "$_eh_lo" in A) _eh_lo=a;; B) _eh_lo=b;; C) _eh_lo=c;; D) _eh_lo=d;; E) _eh_lo=e;; F) _eh_lo=f;; esac
                _eh_tok=${_eh_hi}${_eh_lo}
                ;;
            *) return 1 ;;
        esac
        if [ "$_eh_tok" = 00 ]; then
            _eh_nul_seen=$(( _eh_nul_seen + 1 ))
            [ "$_eh_nul_seen" = 1 ] || return 1
            continue
        fi
        if [ "$_eh_nul_seen" = 0 ]; then
            _eh_got_hex=${_eh_got_hex}${_eh_tok}
        else
            case "$_eh_tok" in
                30) _eh_meta_val=${_eh_meta_val}0 ;;
                31) _eh_meta_val=${_eh_meta_val}1 ;;
                32) _eh_meta_val=${_eh_meta_val}2 ;;
                33) _eh_meta_val=${_eh_meta_val}3 ;;
                34) _eh_meta_val=${_eh_meta_val}4 ;;
                35) _eh_meta_val=${_eh_meta_val}5 ;;
                36) _eh_meta_val=${_eh_meta_val}6 ;;
                37) _eh_meta_val=${_eh_meta_val}7 ;;
                38) _eh_meta_val=${_eh_meta_val}8 ;;
                39) _eh_meta_val=${_eh_meta_val}9 ;;
                3a) _eh_meta_val=${_eh_meta_val}: ;;
                *) return 1 ;;
            esac
        fi
    done
    [ "$_eh_nul_seen" = 1 ] || return 1
    case "$_eh_meta_val" in *:*) ;; *) return 1 ;; esac
    _eh_rc=${_eh_meta_val%%:*}
    _eh_p=${_eh_meta_val#*:}
    case "$_eh_rc" in '' | *[!0-9]*) return 1 ;; esac
    case "$_eh_p" in '' | *[!0-9]*) return 1 ;; esac
    [ "$_eh_rc" = 0 ] || return 1
    [ "$_eh_p" -gt 0 ] 2>/dev/null || return 1
    [ "$_eh_p" != "$$" ] || return 1

    # The EXPECTED hex is the trusted absolute-od encoding of
    # `exec-probe-ok:<pid>\n` for the tracked PID (including the trailing LF
    # byte), normalized through the same argument-taking, zero-subprocess
    # `_eh_norm_hex`. The actual payload hex was parsed directly above from the
    # single NUL-framed pipeline; no bare `tr` exists on this comparison path,
    # so a PATH-shimmed `tr` cannot collapse both sides to a forged constant.
    _eh_want_raw=$(printf 'exec-probe-ok:%s\n' "$_eh_p" \
        | "$_eh_od" -v -An -tx1 2>/dev/null) || return 1
    _eh_want_hex=$(_eh_norm_hex "$_eh_want_raw") || return 1
    [ -n "$_eh_got_hex" ] || return 1
    [ "$_eh_got_hex" = "$_eh_want_hex" ] || return 1
    return 0
}
resolve_exec_helper() {
    exec_helper_kind=""
    exec_helper_bin=""
    _eh_py_path=$(command -v python3 2>/dev/null || true)
    if _eh_probe_ok python3 "$_eh_py_path"; then
        exec_helper_kind=python3
        exec_helper_bin=$_eh_py_path
        return 0
    fi
    _eh_pl_path=$(command -v perl 2>/dev/null || true)
    if _eh_probe_ok perl "$_eh_pl_path"; then
        exec_helper_kind=perl
        exec_helper_bin=$_eh_pl_path
        return 0
    fi
    if _eh_probe_ok python3 /usr/bin/python3; then
        exec_helper_kind=python3
        exec_helper_bin=/usr/bin/python3
        return 0
    fi
    if _eh_probe_ok perl /usr/bin/perl; then
        exec_helper_kind=perl
        exec_helper_bin=/usr/bin/perl
        return 0
    fi
    return 1
}

# R12 P2-1: read the process group ID of `$1` from `/proc/<pid>/stat`. The
# stat line is `pid (comm) state ppid pgrp session ...`; the comm field may
# contain spaces and parentheses, so strip through the LAST `)` and take the
# third whitespace field after it (state=1st, ppid=2nd, pgrp=3rd). Fall back
# to `ps -o pgid= -p` when /proc is unavailable. Prints only the decimal PGID
# and returns 0 when a value was read, 1 otherwise.
read_proc_pgid() {
    _rpp_pid=$1
    _rpp_stat=""
    if [ -r "/proc/$_rpp_pid/stat" ]; then
        _rpp_stat=$(cat "/proc/$_rpp_pid/stat" 2>/dev/null || true)
    fi
    if [ -n "$_rpp_stat" ]; then
        _rpp_rest=${_rpp_stat##*\)}
        # Word splitting is intentional: the fields after `)` are whitespace
        # separated and `set --` addresses them positionally.
        # shellcheck disable=SC2086
        set -- $_rpp_rest
        if [ -n "${3:-}" ]; then
            case "$3" in
                *[!0-9]*) ;;
                *) printf '%s' "$3"; return 0 ;;
            esac
        fi
    fi
    if command -v ps >/dev/null 2>&1; then
        _rpp_ps=$(ps -o pgid= -p "$_rpp_pid" 2>/dev/null | tr -d '[:space:]' || true)
        case "$_rpp_ps" in
            '' | *[!0-9]*) return 1 ;;
            *) printf '%s' "$_rpp_ps"; return 0 ;;
        esac
    fi
    return 1
}

# R12 P2-1 + R13 P2-1: verify a backend capability capture. The capture is
# produced by running each probe as a DIRECT backgrounded command inside the
# capture subshell and recording the exact tracked PID:
#   `_probe_out=$( <backend> <probe> 2>/dev/null & _p=$!; wait "$_p";
#                    [ rc=0 ] && printf 'expected:%s\n' "$_p" )`
# It therefore carries exactly two machine-checked lines:
#   probe-ok:<pid>:<pgid>            (`$2` = 0, setsid)
#   probe-ok:<pid>:<pgid>:<sid>      (`$2` = 1, python3/perl)
#   expected:<exp_pid>               (the backgrounded `$!` the real launch
#                                     will track)
# The token fields must all be non-empty decimal integers, the probed child
# must be the leader of the session it created (pid == pgid and, for the
# three-field form, pid == sid), its PID must differ from this controller's
# `$$`, and its new PGID must differ from the controller's own PGID held in
# `_probe_parent_pgid`. R13 P2-1 additionally requires the token leader PID to
# EQUAL `expected:<exp_pid>`: a forking launcher such as a PATH wrapper running
# `exec /usr/bin/setsid --fork --wait "$@"` makes the inner probe report the
# FORKED child's pid (which is its own pgid) while the backgrounded `$!` is
# the outer `--wait` wrapper PID, so `pid != exp_pid` and the backend is
# rejected (the chain falls through to python3/perl). A genuine backend calls
# setsid(2) in the tracked process itself and execs the probe, so the PID is
# stable across exec and `pid == exp_pid == pgid`. The older identity checks
# still reject an `exit 0` shim (no token / no expected) and an `exec "$@"`
# passthrough (the child stays in the controller's group: pid != pgid and
# pgid == _probe_parent_pgid). Returns 0 on acceptance; sets
# `_pt_pid`/`_pt_pgid`/`_pt_sid` on success.
verify_session_probe_token() {
    _vpt_out=$1
    _vpt_have_sid=$2
    _pt_pid=""
    _pt_pgid=""
    _pt_sid=""

    # Split the captured stream into the single `probe-ok:` token line and the
    # single `expected:` tracked-PID line. Command substitution strips the
    # trailing newline; the internal separator between the two lines remains.
    _vpt_token=""
    _vpt_expected=""
    _vpt_bad=0
    _vpt_rest_lines=$_vpt_out
    while [ -n "$_vpt_rest_lines" ]; do
        case "$_vpt_rest_lines" in
            *"$nl"*)
                _vpt_line=${_vpt_rest_lines%%"$nl"*}
                _vpt_rest_lines=${_vpt_rest_lines#*"$nl"}
                ;;
            *)
                _vpt_line=$_vpt_rest_lines
                _vpt_rest_lines=""
                ;;
        esac
        case "$_vpt_line" in
            probe-ok:*)
                # Exactly one token line is allowed.
                [ -z "$_vpt_token" ] || _vpt_bad=1
                _vpt_token=$_vpt_line
                ;;
            expected:*)
                # Exactly one expected-PID line is allowed.
                [ -z "$_vpt_expected" ] || _vpt_bad=1
                _vpt_expected=${_vpt_line#expected:}
                ;;
            "")
                # Tolerate a stray blank line.
                ;;
            *)
                # Any other output line means the backend printed more than the
                # two machine-checked lines.
                _vpt_bad=1
                ;;
        esac
    done
    [ "$_vpt_bad" = 0 ] || return 1
    [ -n "$_vpt_token" ] || return 1
    case "$_vpt_expected" in '' | *[!0-9]*) return 1 ;; esac

    _vpt_body=${_vpt_token#probe-ok:}
    _vpt_f1=${_vpt_body%%:*}
    _vpt_rest=${_vpt_body#*:}
    # A colon must separate the first field.
    [ "$_vpt_rest" != "$_vpt_body" ] || return 1
    if [ "$_vpt_have_sid" = 1 ]; then
        # Three fields total: pid:pgid:sid, with no fourth colon.
        case "$_vpt_rest" in
            *:*) ;;
            *) return 1 ;;
        esac
        _vpt_f2=${_vpt_rest%%:*}
        _vpt_f3=${_vpt_rest#*:}
        case "$_vpt_f3" in
            *:*) return 1 ;;
        esac
    else
        # Two fields total: pid:pgid, with no further colon.
        case "$_vpt_rest" in
            *:*) return 1 ;;
        esac
        _vpt_f2=$_vpt_rest
        _vpt_f3=""
    fi

    case "$_vpt_f1" in '' | *[!0-9]*) return 1 ;; esac
    case "$_vpt_f2" in '' | *[!0-9]*) return 1 ;; esac
    if [ "$_vpt_have_sid" = 1 ]; then
        case "$_vpt_f3" in '' | *[!0-9]*) return 1 ;; esac
        _pt_sid=$_vpt_f3
    fi

    # R13 P2-1: the token's leader PID must be the exact PID the probe harness
    # backgrounded and tracked via `$!` (the same `&` + `$!` structure the real
    # cargo/evaluator launches use). A forking wrapper breaks this equality.
    [ "$_vpt_f1" = "$_vpt_expected" ] || return 1

    # The isolated child is its own session/group leader.
    [ "$_vpt_f1" = "$_vpt_f2" ] || return 1
    if [ "$_vpt_have_sid" = 1 ]; then
        [ "$_vpt_f1" = "$_vpt_f3" ] || return 1
    fi
    # It is neither the controller process nor a member of the controller's
    # process group: a genuine setsid(2) created a brand-new group.
    [ "$_vpt_f1" != "$$" ] || return 1
    if [ -n "$_probe_parent_pgid" ]; then
        [ "$_vpt_f2" != "$_probe_parent_pgid" ] || return 1
    fi

    _pt_pid=$_vpt_f1
    _pt_pgid=$_vpt_f2
    return 0
}

# True only when the physical path `$1` is the tree under test or lives beneath
# it. The pattern is anchored on the exact `$pwd_real` prefix plus `/`, so a
# sibling directory such as `/tmp/cand-evil` never matches `/tmp/cand`.
is_within_tree() {
    case "$1" in
        "$pwd_real" | "$pwd_real"/*) return 0 ;;
        *) return 1 ;;
    esac
}

# True only when `$1` is an executable regular file that is not itself a
# symlink AND whose physical parent directory is contained in the tree under
# test. This never auto-executes a symlink whose target could live outside
# `$pwd_real` (for example `target/debug/spawn-eval -> /tmp/outside/evil`),
# and the parent capture is newline-safe so a trailing-newline sibling cannot
# be truncated into a false prefix match.
is_in_tree_exec_file() {
    _itf_path=$1
    is_exec_file "$_itf_path" || return 1
    # R13 P2-3: enforce the magic gate explicitly at this boundary too (it is
    # already applied inside `is_exec_file`), so prebuilt discovery
    # (`target/{debug,release}/spawn-eval`) and the post-build fallback artifact
    # check can never accept a zero-byte / non-magic ENOEXEC file even if the
    # predicate is later refactored.
    has_exec_magic "$_itf_path" || return 1
    [ ! -L "$_itf_path" ] || return 1
    _itf_dir=$(dirname "$_itf_path")
    capture_physical_dir "$_itf_dir" || return 1
    _itf_dir_real=$CAPTURED_DIR
    is_within_tree "$_itf_dir_real"
}

# True only when `$1` looks like a Spawn workspace checkout: a root
# `Cargo.toml` that declares the `crates/spawn-core` workspace member and the
# member's own manifest. This marker is specific to the Spawn tree and is what
# separates a real candidate/baseline checkout from an arbitrary cwd such as
# `/tmp` or `/`.
is_spawn_checkout() {
    [ -f "$1/Cargo.toml" ] \
        && [ -f "$1/crates/spawn-core/Cargo.toml" ] \
        && grep -q 'crates/spawn-core' "$1/Cargo.toml"
}

# Resolve `$1` to a physical absolute path even when trailing components do
# not exist yet, assigning the result to the global `RESOLVED_DIR` (never
# printing it for `$(...)` capture, which would strip newlines). Relative
# input is anchored against `$pwd_real`. The deepest existing ancestor is
# resolved with the newline-safe `capture_physical_dir` (physical, so symlinks
# are followed to their real location); the peeled non-directory tail is then
# re-appended. The function FAILS CLOSED (returns 1) when:
#   - the input path contains a newline;
#   - a peeled component is an existing entry that is not a directory
#     (R5 P2-3: a regular file, FIFO, socket, device, dangling symlink, or
#     symlink to a non-directory cannot become a target directory);
#   - a peeled component is a symlink that does not resolve to a directory;
#   - an unresolved literal `..` segment is encountered;
# rather than silently joining a traversal that could escape the tree.
resolve_physical_dir() {
    RESOLVED_DIR=""
    _rp_path=$1
    if has_newline "$_rp_path"; then
        return 1
    fi
    case "$_rp_path" in
        /*) ;;
        *) _rp_path=$pwd_real/$_rp_path ;;
    esac

    # Strip every trailing slash while preserving the root `/`.
    while [ "$_rp_path" != "/" ] && [ "${_rp_path%/}" != "$_rp_path" ]; do
        _rp_path=${_rp_path%/}
    done

    _rp_tail=""
    _rp_cur=$_rp_path
    while [ ! -d "$_rp_cur" ]; do
        # R5 P2-3: any existing entry here that is not a directory (including
        # a symlink, whether dangling or pointing at a non-directory) cannot
        # be peeled as a missing tail component. Fail closed instead of
        # returning e.g. `$pwd_real/README.md` as a build directory.
        if [ -L "$_rp_cur" ] || [ -e "$_rp_cur" ]; then
            return 1
        fi
        _rp_base=${_rp_cur##*/}
        # An unresolved `..` segment in the peeled tail is a traversal the
        # lexical peel cannot make physical safely; reject it.
        if [ "$_rp_base" = ".." ]; then
            return 1
        fi
        if [ "$_rp_base" != "." ] && [ -n "$_rp_base" ]; then
            if [ -n "$_rp_tail" ]; then
                _rp_tail=$_rp_base/$_rp_tail
            else
                _rp_tail=$_rp_base
            fi
        fi
        _rp_cur=${_rp_cur%/*}
        if [ -z "$_rp_cur" ]; then
            _rp_cur=/
        fi
    done

    [ -d "$_rp_cur" ] || return 1
    capture_physical_dir "$_rp_cur" || return 1
    _rp_real=$CAPTURED_DIR
    if [ -n "$_rp_tail" ]; then
        if [ "$_rp_real" = "/" ]; then
            RESOLVED_DIR="/$_rp_tail"
        else
            RESOLVED_DIR="$_rp_real/$_rp_tail"
        fi
    else
        RESOLVED_DIR=$_rp_real
    fi
    has_newline "$RESOLVED_DIR" && return 1
    return 0
}

# R5 P2-4: immediately before the fallback `cargo build`, verify the exact
# target layout so a symlinked `target` or `target/debug` cannot redirect
# build artifacts outside the checkout (the post-build containment check runs
# only AFTER cargo has already written files). Sets nothing on success;
# returns 1 when any layout invariant fails.
prebuild_layout_is_contained() {
    [ ! -L "$target_dir" ] || return 1
    if [ -e "$target_dir" ]; then
        [ -d "$target_dir" ] || return 1
    fi

    [ ! -L "$target_dir/debug" ] || return 1
    if [ -e "$target_dir/debug" ]; then
        [ -d "$target_dir/debug" ] || return 1
    fi

    resolve_physical_dir "$target_dir/debug" || return 1
    is_within_tree "$RESOLVED_DIR" || return 1

    # The output path must not already be a symlink (which could point the
    # produced artifact at an outside file) or a directory (which would block
    # the cargo output).
    [ ! -L "$target_dir/debug/spawn-eval" ] || return 1
    [ ! -d "$target_dir/debug/spawn-eval" ] || return 1
    return 0
}

golden="$pwd_real/evals/observer/golden_cases.json"

# R5 P2-5: the fixture and every parent component must be genuine in-tree
# non-symlink directories/files. This runs BEFORE the missing-golden branch so
# a symlinked `evals` or `evals/observer` (even one whose target lacks the
# dataset) is rejected as a candidate fixture fault (exit 1) rather than
# falling into the baseline/missing classification. The condition also enters
# the block for an existing/symlinked golden path; a plainly absent golden in a
# real tree falls through to the clean missing-golden branch below.
if [ -L "$pwd_real/evals" ] \
    || [ -L "$pwd_real/evals/observer" ] \
    || [ -L "$golden" ] \
    || [ -e "$golden" ]; then
    _fixture_ok=1
    if [ -L "$pwd_real/evals" ] || [ ! -d "$pwd_real/evals" ]; then
        _fixture_ok=0
    fi
    if [ -L "$pwd_real/evals/observer" ] || [ ! -d "$pwd_real/evals/observer" ]; then
        _fixture_ok=0
    fi
    if [ -L "$golden" ] || [ ! -f "$golden" ]; then
        _fixture_ok=0
    fi
    if [ "$_fixture_ok" = 1 ]; then
        capture_physical_dir "$pwd_real/evals/observer" || _fixture_ok=0
        if [ "$_fixture_ok" = 1 ] && ! is_within_tree "$CAPTURED_DIR"; then
            _fixture_ok=0
        fi
    fi
    if [ "$_fixture_ok" != 1 ]; then
        log_err "check-observer-eval: candidate golden fixture must be a non-symlink regular file under non-symlink in-tree evals/observer ($golden); refusing to replay a symlinked or out-of-tree fixture"
        exit 1
    fi
fi

if [ ! -f "$golden" ]; then
    # R4 P2-2: a directory that is not a Spawn checkout is a usage/harness
    # fault regardless of `SPAWN_BASELINE_TREE` (running from `/tmp` with
    # `SPAWN_BASELINE_TREE=/tmp` or `/` must exit 2, not 0/1).
    if ! is_spawn_checkout "$pwd_real"; then
        log_err "check-observer-eval: usage: run from a Spawn checkout containing $golden (cwd=$pwd_real is not a Spawn checkout)"
        exit 2
    fi

    # A gate baseline job runs against the pinned pre-feature baseline tree:
    # gate.sh exports SPAWN_BASELINE_TREE="$work/baseline" for every job_run,
    # including the baseline run whose tree is that same directory. The pinned
    # baseline predates evals/observer/golden_cases.json AND the `crates/spawn-eval`
    # crate, so the scenario is not applicable there; skip with success
    # instead of exiting 2, which the gate classifies as a base/harness error
    # and would withhold a verdict. The skip is allowed only when the baseline
    # is exactly the tree under test and still lacks the eval crate.
    if [ -n "${SPAWN_BASELINE_TREE-}" ] && [ -d "$SPAWN_BASELINE_TREE" ]; then
        if ! capture_physical_dir "$SPAWN_BASELINE_TREE"; then
            log_err "check-observer-eval: SPAWN_BASELINE_TREE=$SPAWN_BASELINE_TREE cannot be resolved to a newline-free physical directory"
            exit 2
        fi
        base_real=$CAPTURED_DIR
        if [ "$base_real" = "$pwd_real" ] && [ ! -d "$pwd_real/crates/spawn-eval" ]; then
            log_info "check-observer-eval: pre-feature baseline has no $golden; skipping"
            exit 0
        fi
    fi

    # A verified Spawn candidate/checkout without its dataset is a candidate
    # failure (exit 1), not a harness fault: the tree under test is expected
    # to carry the golden fixture this feature adds (and a post-feature tree
    # that already has `crates/spawn-eval` but no dataset is the same case).
    log_err "check-observer-eval: missing candidate dataset $golden (invoke from the candidate tree under test)"
    exit 1
fi

bin=""

# R14 P2-1/P2-2: resolve the verified raw-exec helper once, before any launch
# decision. Failure is non-fatal: with no working helper the pinned tail keeps
# the R13 tracked-background path and the fallback keeps its pure `setsid sh`
# path / pgroup launchers (the fallback selection below still refuses when no
# session backend exists).
resolve_exec_helper || true

# 1. Explicit caller pin (the prescribed verification exports this). The
#    variable presence is tested with `${SPAWN_EVAL_BIN+set}` so an explicitly
#    EMPTY value is rejected instead of silently falling back to discovery. A
#    relative pin is anchored to the physical tree under test and must be a
#    concrete executable regular file; never fall back to `$PATH` or to
#    another candidate when the pin is unusable.
if [ "${SPAWN_EVAL_BIN+set}" = set ]; then
    if [ -z "$SPAWN_EVAL_BIN" ]; then
        log_err "check-observer-eval: SPAWN_EVAL_BIN is set but empty"
        exit 2
    fi
    if has_newline "$SPAWN_EVAL_BIN"; then
        log_err "check-observer-eval: SPAWN_EVAL_BIN must not contain a newline"
        exit 2
    fi
    case "$SPAWN_EVAL_BIN" in
        /*) explicit_bin=$SPAWN_EVAL_BIN ;;
        *) explicit_bin=$pwd_real/$SPAWN_EVAL_BIN ;;
    esac
    if ! is_exec_file "$explicit_bin"; then
        log_err "check-observer-eval: SPAWN_EVAL_BIN=$SPAWN_EVAL_BIN is not an executable regular file ($explicit_bin)"
        exit 2
    fi
    bin=$explicit_bin
fi

# 2-4. Only resolve and probe the tree's own build directories when no
#      explicit pin was supplied. An explicit `SPAWN_EVAL_BIN` skips all
#      target-dir validation (the gate pins a built binary by absolute path,
#      which may live in a shared `CARGO_TARGET_DIR` outside the checkout).
target_dir=""
default_target=""
default_target_ok=0
RESOLVED_DIR=""

if [ -z "$bin" ]; then
    # Resolve the tree's default `target/` physically and require containment.
    if resolve_physical_dir "$pwd_real/target"; then
        default_target=$RESOLVED_DIR
    fi
    if [ -n "$default_target" ] && is_within_tree "$default_target"; then
        default_target_ok=1
    fi

    if [ -n "${CARGO_TARGET_DIR-}" ]; then
        cand_real=""
        if has_newline "$CARGO_TARGET_DIR"; then
            # R5 P2-2: a newline-bearing target dir is never usable; ignore it
            # and fall back to the contained default (fail closed to the tree).
            log_err "check-observer-eval: CARGO_TARGET_DIR contains a newline; ignoring it and using the contained default target"
        else
            case "$CARGO_TARGET_DIR" in
                /*) cand_input=$CARGO_TARGET_DIR ;;
                *) cand_input=$pwd_real/$CARGO_TARGET_DIR ;;
            esac
            if resolve_physical_dir "$cand_input"; then
                cand_real=$RESOLVED_DIR
            fi
        fi
        if [ -n "$cand_real" ] && is_within_tree "$cand_real"; then
            target_dir=$cand_real
        else
            log_err "check-observer-eval: ignoring out-of-tree or unresolvable CARGO_TARGET_DIR=$CARGO_TARGET_DIR (resolved=${cand_real:-<none>})"
            if [ "$default_target_ok" = 1 ]; then
                target_dir=$default_target
            else
                log_err "check-observer-eval: default target $pwd_real/target is not contained in the tree; refusing to use an out-of-tree build directory"
                exit 2
            fi
        fi
    else
        if [ "$default_target_ok" = 1 ]; then
            target_dir=$default_target
        else
            log_err "check-observer-eval: default target directory $pwd_real/target resolves outside $pwd_real (resolved=${default_target:-<unresolvable>}); refusing to run an out-of-tree build"
            exit 2
        fi
    fi

    # Well-known target locations, each accepted only as a contained,
    # non-symlink executable regular file.
    if is_in_tree_exec_file "$target_dir/debug/spawn-eval"; then
        bin=$target_dir/debug/spawn-eval
    elif is_in_tree_exec_file "$target_dir/release/spawn-eval"; then
        bin=$target_dir/release/spawn-eval
    elif [ "$default_target_ok" = 1 ] \
        && is_in_tree_exec_file "$default_target/release/spawn-eval"; then
        bin=$default_target/release/spawn-eval
    elif [ "$default_target_ok" = 1 ] \
        && is_in_tree_exec_file "$default_target/debug/spawn-eval"; then
        bin=$default_target/debug/spawn-eval
    fi

    # Last resort: build the frozen debug binary in a BRAND-NEW private
    # in-tree target root. The R5 P2-4 layout guard runs BEFORE cargo, but
    # even a non-symlink `target/` and `target/debug/` can contain
    # intermediate symlinked directories such as `target/debug/deps ->
    # /tmp/outside_deps`; cargo would write build artifacts through those
    # links outside the checkout. R6 P2-1 therefore creates a fresh empty
    # `target/.check-observer-eval.$$.<128-bit-nonce>` directory (0700; R9
    # P2-2 replaced the old mktemp `XXXXXX`/PID-glob scheme with a random
    # nonce and exact-path cleanup) and pins CARGO_TARGET_DIR,
    # CARGO_BUILD_BUILD_DIR and `--target-dir` all to it, so `debug/` and
    # `debug/deps/` cannot pre-exist as external symlinks. R7/R8/R9: an
    # idempotent exact-path cleanup helper plus separate EXIT/INT/TERM traps
    # remove the private root on every path (INT -> 130, TERM -> 143), the
    # tracked children run under setsid with bounded TERM->KILL group
    # escalation (R9 P2-1), and each setup command that can fail under
    # `set -e` is checked and mapped to exit 2 instead of leaking the
    # command's raw status (typically 1).
    if [ -z "$bin" ]; then
        # R9 P2-1/P2-2 + R10 P2-1: fallback cancellation state.
        # `fallback_target` is the exact private root assigned below from a
        # PID + 128-bit random nonce; cleanup removes ONLY that path (no glob
        # sweep). `active_child_pid` is the tracked background launch PID,
        # which is ALWAYS also the isolated session/process-group leader
        # (PGID == PID == $!) because every fallback child is launched through
        # the portable session launcher selected just below; `child_armed` is 1
        # across each `&`-to-`wait` window; `last_bg_pid` records the previous
        # launch's PID so the trap's `$!` recovery can prove a NEW background
        # job ran. All state is initialized here, immediately before fallback
        # setup, so no trap or helper observes an unset variable under `set -u`.
        fallback_target=""
        active_child_pid=""
        child_armed=0
        last_bg_pid=""

        # R10 P2-1 selected an ordered portable session/process-group
        # launcher BEFORE creating `$fallback_target`; R11 P2-1 replaced a
        # bare `command -v` with a real capability call; R12 P2-1 closes the
        # remaining shim hole: an `exit 0` or `exec "$@"` fake `setsid`
        # (or a fake python3/perl) makes the old zero-output/exit-status
        # probe pass without creating any session. Each backend now reports
        # the kernel identities of the child it actually isolated and the
        # token is verified by `verify_session_probe_token` (pid == pgid
        # [== sid], pid != $$, new pgid != the controller's own pgid captured
        # via `read_proc_pgid`). A rejected backend falls through to the next;
        # with none genuinely working the fallback refuses with exit 2 and
        # points at SPAWN_EVAL_BIN / a prebuilt target. No fallback directory
        # has been created at this point (Probes O1/O2/O3 and P2, plus the
        # retained I3-* cases, under dash and bash).
        pgroup_mode=""
        _probe_parent_pgid=$(read_proc_pgid "$$" 2>/dev/null || printf '')
        case "$_probe_parent_pgid" in
            '' | *[!0-9]*) _probe_parent_pgid="" ;;
        esac

        if [ -z "$pgroup_mode" ] && command -v setsid >/dev/null 2>&1; then
            # The inner `sh` inspects its OWN PID/PGID after setsid(2): the
            # backgrounded probe child is not a group leader under `set +m`,
            # so real util-linux setsid calls setsid(2) directly and execs
            # `sh` at the new session leader PID; the token then has
            # pid == pgid and both differ from the controller and its group.
            # An `exit 0` shim prints nothing; an `exec "$@"` passthrough
            # leaves the child in the controller's group and yields
            # pid != pgid with pgid == _probe_parent_pgid.
            #
            # R13 P2-1: the probe is launched as a DIRECT backgrounded command
            # inside the capture subshell so `_probe_bg_p=$!` is the exact PID
            # the real `<launcher> ... &` path tracks. After `wait` succeeds the
            # harness appends `expected:<_probe_bg_p>`; the verifier requires the
            # token leader PID to equal it. A PATH wrapper that does
            # `exec /usr/bin/setsid --fork --wait "$@"` reports the FORKED
            # child's pid (== its pgid) while `$!` is the outer waiting wrapper
            # PID, so the equality fails and the backend is rejected; genuine
            # setsid keeps one PID across setsid(2)+exec and matches.
            _probe_out=$(
                setsid sh -c 'p=$$; pg=""; if [ -r "/proc/$p/stat" ]; then s=$(cat "/proc/$p/stat" 2>/dev/null || true); rest=${s##*\)}; set -- $rest; pg=${3:-}; fi; if [ -z "$pg" ] && command -v ps >/dev/null 2>&1; then pg=$(ps -o pgid= -p "$p" 2>/dev/null | tr -d "[:space:]"); fi; printf "probe-ok:%s:%s\n" "$p" "$pg"' 2>/dev/null &
                _probe_bg_p=$!
                _probe_rc=0
                wait "$_probe_bg_p" || _probe_rc=$?
                if [ "$_probe_rc" -eq 0 ]; then
                    printf 'expected:%s\n' "$_probe_bg_p"
                fi
            ) || true
            if verify_session_probe_token "$_probe_out" 0; then
                pgroup_mode=setsid
            fi
        fi
        if [ -z "$pgroup_mode" ] && command -v python3 >/dev/null 2>&1; then
            # CPython's os.setsid() returns None; read the new session id
            # back with os.getsid(0) so the token carries pid/pgid/sid. The
            # R13 P2-1 tracked-`$!` capture applies here too, so a forking
            # python3 wrapper cannot spoof the identity token.
            _probe_out=$(
                python3 -I -c 'import os; os.setsid(); pid=os.getpid(); pgid=os.getpgrp(); sid=os.getsid(0); print("probe-ok:%d:%d:%d" % (pid, pgid, sid))' 2>/dev/null &
                _probe_bg_p=$!
                _probe_rc=0
                wait "$_probe_bg_p" || _probe_rc=$?
                if [ "$_probe_rc" -eq 0 ]; then
                    printf 'expected:%s\n' "$_probe_bg_p"
                fi
            ) || true
            if verify_session_probe_token "$_probe_out" 1; then
                pgroup_mode=python3
            fi
        fi
        if [ -z "$pgroup_mode" ] && command -v perl >/dev/null 2>&1; then
            # R13 P2-1: same tracked-`$!` capture for the perl backend.
            _probe_out=$(
                perl -MPOSIX -e 'my $sid=POSIX::setsid(); my $pid=$$; my $pgid=POSIX::getpgrp(); exit 1 unless defined($sid) && $sid > 0 && $sid == $pid && $pgid == $pid; print "probe-ok:$pid:$pgid:$sid\n";' 2>/dev/null &
                _probe_bg_p=$!
                _probe_rc=0
                wait "$_probe_bg_p" || _probe_rc=$?
                if [ "$_probe_rc" -eq 0 ]; then
                    printf 'expected:%s\n' "$_probe_bg_p"
                fi
            ) || true
            if verify_session_probe_token "$_probe_out" 1; then
                pgroup_mode=perl
            fi
        fi
        if [ -z "$pgroup_mode" ]; then
            log_err "check-observer-eval: refusing fallback build: no genuine setsid, python3, or perl session-isolation probe succeeded (a present backend may be an exit-0/exec shim); pass SPAWN_EVAL_BIN or prebuild target/debug/spawn-eval"
            exit 2
        fi

        # R9 P2-2 + R10 P2-2: delete ONLY the exact private root this
        # controller created. There is intentionally no
        # `.check-observer-eval.$$.*` glob: two containers sharing one
        # checkout can share `$$`, and a glob would delete the sibling's live
        # root (Probe J). R10 P2-2 makes the EXIT removal interrupt-safe and
        # retry-safe:
        #   - `trap '' INT TERM` ignores INT/TERM for the remainder of teardown
        #     in the controller; the disposition is inherited by the `rm`/
        #     `chmod` children and survives their `exec` (SIG_IGN is preserved
        #     across execve), so a Ctrl-C sent to the whole foreground group
        #     while `rm -rf` is deleting the tree cannot kill `rm` mid-tree
        #     (Probe L). This runs inside the EXIT trap, after any INT/TERM
        #     cancel handler has already done its own child teardown.
        #   - `fallback_target` is cleared ONLY after the exact path is
        #     confirmed gone (or after a chmod-retry second pass succeeds), so
        #     a signal arriving in the window before `trap ''` takes effect
        #     still leaves the path intact for the EXIT removal to finish; the
        #     helper stays idempotent for the EXIT trap after a cancel call.
        cleanup_fallback_target() {
            trap '' INT TERM
            if [ -n "$fallback_target" ]; then
                _cleanup_dir=$fallback_target
                # R12 P2-4: the parent of the exact private root is the
                # per-target directory (normally `$pwd_real/target`). If an
                # unprivileged fallback child chmods that parent to mode 000,
                # every removal of the root fails with EACCES and even
                # `[ ! -e "$_cleanup_dir" ]` / `[ ! -L ... ]` evaluate true
                # because stat/lstat through the unsearchable parent fail;
                # the old absence test then faked success and the controller
                # exited 0 with the tree leaked (Probe R). A removal pass is
                # accepted ONLY when rm itself returned 0, the parent is
                # still a searchable directory, and the exact root is
                # genuinely absent. The controller never chmods the parent:
                # an unsearchable parent is a fail-closed teardown fault.
                _cleanup_parent=${_cleanup_dir%/*}
                case "$_cleanup_parent" in
                    "$_cleanup_dir") _cleanup_parent=. ;;
                    "") _cleanup_parent=/ ;;
                esac
                _cleanup_ok=0
                if rm -rf -- "$_cleanup_dir" 2>/dev/null \
                    && [ -d "$_cleanup_parent" ] && [ -x "$_cleanup_parent" ] \
                    && [ ! -e "$_cleanup_dir" ] && [ ! -L "$_cleanup_dir" ]; then
                    _cleanup_ok=1
                fi
                if [ "$_cleanup_ok" != 1 ]; then
                    chmod -R -- u+rwx "$_cleanup_dir" 2>/dev/null || true
                    if rm -rf -- "$_cleanup_dir" 2>/dev/null \
                        && [ -d "$_cleanup_parent" ] && [ -x "$_cleanup_parent" ] \
                        && [ ! -e "$_cleanup_dir" ] && [ ! -L "$_cleanup_dir" ]; then
                        _cleanup_ok=1
                    fi
                fi
                if [ "$_cleanup_ok" = 1 ]; then
                    fallback_target=""
                    return 0
                fi
                # R11 P2-3 + R12 P2-4: both removal attempts failed to prove
                # the exact root gone (an immutable entry, an unremovable
                # tree, a shadowing `rm`, or an unsearchable 000 parent).
                # Report the leak ONCE and return failure so the normal exit
                # path promotes a successful evaluator run to exit 2. Clear
                # `fallback_target` BEFORE returning so the EXIT trap's second
                # invocation is a silent no-op and the diagnostic is never
                # logged twice (Probes N and R).
                log_err "check-observer-eval: failed to remove private fallback target $_cleanup_dir"
                fallback_target=""
                return 1
            fi
            return 0
        }

        # R9 P2-1 + R10 P2-1: stop one tracked background child. Every
        # fallback child is launched through the selected session launcher
        # (setsid/python3/perl) directly at its `case` site, so the tracked
        # PID is the launcher/command PID and is ALWAYS a process-group leader
        # with PGID == PID; the whole build/eval group (cargo's rustc and
        # build-script grandchildren, a stub's background sleep, an
        # evaluator's children) is therefore signalled via `-"$_tac_pid"`.
        # Escalation is bounded TERM -> ~0.5s grace -> KILL, then the direct
        # child is reaped and the group is given a bounded settle window so
        # killed grandchildren vanish before the private root is deleted.
        terminate_active_child() {
            _tac_pid=$1

            # TERM the group first and the direct PID as well. The direct
            # signal covers the brief window before the python/perl launcher
            # has called setsid(2) (or before setsid(2) has established the new
            # group); a `kill -TERM -<pid>` whose group does not exist yet
            # returns ESRCH and is ignored. The group operand is written
            # `-"$_tac_pid"` with no `--`: dash and bash both parse a
            # leading-dash numeric operand as the process-group id.
            kill -TERM "-$_tac_pid" 2>/dev/null || true
            kill -TERM "$_tac_pid" 2>/dev/null || true

            # Bounded graceful window: 10 slices of 0.05s (~0.5s), well under
            # the Probe A/B/I/I3 2s budget while giving a responsive cargo/eval
            # a moment to unwind. GNU sleep accepts fractional seconds; the
            # `|| sleep 1` fallback keeps the loop correct on integer-only
            # sleeps (this host uses coreutils). Note `kill -0` still succeeds
            # on a terminated-but-unreaped zombie, so the loop may run the full
            # window even for an instant death; we never block on `wait` here,
            # which is what would hang on a TERM-ignoring child.
            _tac_tries=0
            while [ "$_tac_tries" -lt 10 ]; do
                _tac_alive=0
                if kill -0 "-$_tac_pid" 2>/dev/null; then
                    _tac_alive=1
                elif kill -0 "$_tac_pid" 2>/dev/null; then
                    _tac_alive=1
                fi
                if [ "$_tac_alive" = 0 ]; then
                    break
                fi
                sleep 0.05 2>/dev/null || sleep 1
                _tac_tries=$((_tac_tries + 1))
            done

            # Escalate to unblockable KILL for anything still present.
            kill -KILL "-$_tac_pid" 2>/dev/null || true
            kill -KILL "$_tac_pid" 2>/dev/null || true

            # Reap the tracked direct child so it does not linger as a zombie
            # (this is safe now: KILL has already been sent).
            wait "$_tac_pid" 2>/dev/null || true

            # Bounded settle for the process group: wait until no member
            # (including KILLed grandchildren being reaped by init) remains,
            # so a later `rm -rf` of the private root cannot race a live
            # rustc/build-script process holding files inside it.
            _tac_settle=0
            while [ "$_tac_settle" -lt 10 ] && kill -0 "-$_tac_pid" 2>/dev/null; do
                sleep 0.05 2>/dev/null || sleep 1
                _tac_settle=$((_tac_settle + 1))
            done
        }

        cancel_with_signal() {
            _cancel_rc=$1
            # Ignore further INT/TERM so a repeated signal cannot re-enter
            # the handler while the child is escalated/reaped and the root
            # removed.
            trap '' INT TERM
            _target_pid=$active_child_pid
            # Close the window between `cmd &` and `active_child_pid=$!`: if
            # the signal landed after the async launch but before the PID was
            # recorded, `$!` is the newest background PID. Accept it only when
            # it differs from `last_bg_pid` (the previous launch's PID), which
            # proves a NEW `&` already ran (for the first launch `last_bg_pid`
            # is empty, so any non-empty `$!` qualifies).
            if [ -z "$_target_pid" ] && [ "$child_armed" = 1 ]; then
                set +u
                _cur_bg=$!
                set -u
                if [ -n "$_cur_bg" ] && [ "$_cur_bg" != "$last_bg_pid" ]; then
                    _target_pid=$_cur_bg
                fi
            fi
            active_child_pid=""
            child_armed=0
            if [ -n "$_target_pid" ]; then
                terminate_active_child "$_target_pid"
            fi
            # R11 P2-3: cleanup may now return 1 when the root survives; the
            # cancellation status (130/143) must still be reached, and the EXIT
            # trap performs the idempotent second pass.
            cleanup_fallback_target || true
            exit "$_cancel_rc"
        }

        if ! prebuild_layout_is_contained; then
            log_err "check-observer-eval: refusing fallback cargo build: target layout under $target_dir is not a contained non-symlink directory (R5 P2-4 guard); no build was invoked"
            exit 2
        fi

        # 1. Ensure `$target_dir` itself is a non-symlink directory physically
        #    inside `$pwd_real`; create it only after the physical resolution
        #    proves the missing path stays in the tree.
        if [ -L "$target_dir" ]; then
            log_err "check-observer-eval: refusing fallback build: target directory $target_dir is a symlink"
            exit 2
        fi
        if [ ! -e "$target_dir" ]; then
            if ! resolve_physical_dir "$target_dir" || ! is_within_tree "$RESOLVED_DIR"; then
                log_err "check-observer-eval: refusing fallback build: target directory $target_dir cannot be resolved inside $pwd_real"
                exit 2
            fi
            if ! mkdir -p -- "$target_dir"; then
                log_err "check-observer-eval: cannot create target directory $target_dir"
                exit 2
            fi
        fi
        if [ ! -d "$target_dir" ] || [ -L "$target_dir" ]; then
            log_err "check-observer-eval: refusing fallback build: target directory $target_dir is not a non-symlink directory"
            exit 2
        fi
        if ! capture_physical_dir "$target_dir" || ! is_within_tree "$CAPTURED_DIR"; then
            log_err "check-observer-eval: refusing fallback build: target directory $target_dir is not physically inside $pwd_real"
            exit 2
        fi

        # 2. Generate the 128-bit random nonce BEFORE creating any directory
        #    (R9 P2-2). The name is `target/.check-observer-eval.$$.<32 hex>`:
        #    the PID segment aids diagnosis and the nonce makes two
        #    controllers that share a checkout AND the same shell PID (for
        #    example two containers with identical PID namespaces) choose
        #    distinct roots. A failure to read 32 hex chars is a harness fault
        #    (exit 2) rather than a predictable/empty name.
        _nonce=$(od -v -An -tx1 -N16 /dev/urandom 2>/dev/null | tr -cd '0-9a-fA-F') || _nonce=""
        if [ "${#_nonce}" -lt 32 ]; then
            log_err "check-observer-eval: cannot read 128 bits of randomness from /dev/urandom for private fallback target"
            exit 2
        fi
        fallback_target="$target_dir/.check-observer-eval.$$.$_nonce"

        # Arm the cleanup/cancellation traps FIRST, then create the exact
        # private root atomically with `mkdir -m 0700`. There is no command
        # substitution whose creation could outrun the assignment: the name is
        # already fixed in `fallback_target`, and the EXIT trap removes that
        # exact path on normal completion and on `exit 2` setup failures;
        # INT/TERM route through `cancel_with_signal`, which stops the tracked
        # background child/group, removes the root, and exits 130/143. That
        # `exit` also runs the EXIT trap, but the helper is idempotent (it
        # clears `fallback_target` before removing and, on R11 P2-3 removal
        # failure, after logging). The `|| true` keeps a reported teardown
        # failure inside the trap from overriding the explicit exit status;
        # the normal fallback path handles the cleanup return itself and maps
        # a leaked root to exit 2.
        trap 'cleanup_fallback_target || true' EXIT
        trap 'cancel_with_signal 130' INT
        trap 'cancel_with_signal 143' TERM
        if ! mkdir -m 0700 -- "$fallback_target"; then
            fallback_target=""
            log_err "check-observer-eval: cannot create a private fallback target under $target_dir"
            exit 2
        fi
        if ! chmod -- 0700 "$fallback_target"; then
            log_err "check-observer-eval: cannot set 0700 permissions on private fallback target $fallback_target"
            exit 2
        fi
        if ! capture_physical_dir "$fallback_target" || ! is_within_tree "$CAPTURED_DIR"; then
            log_err "check-observer-eval: private fallback target $fallback_target escapes the tree under $pwd_real"
            exit 2
        fi

        log_err "check-observer-eval: no in-tree prebuilt spawn-eval found; running frozen cargo build in private target $fallback_target"
        # 3. Pin BOTH cargo output environment variables and --target-dir to
        #    the fresh empty root so no pre-existing symlinked intermediate
        #    directory can redirect artifacts outside the checkout. The build
        #    runs as a TRACKED BACKGROUND child launched directly through the
        #    selected session launcher (R9 P2-1 + R10 P2-1) and the controller
        #    waits on its PID: a trapped INT/TERM breaks that `wait`
        #    immediately (a POSIX shell may defer a trapped signal while
        #    waiting on a foreground child), and the cancel handler signals the
        #    child's whole process group with bounded TERM/KILL escalation and
        #    reaps it. Each branch backgrounds the LAUNCHER command itself (no
        #    wrapper function/subshell), so `active_child_pid=$!` on the next
        #    line is exactly the setsid/python3/perl PID that becomes the group
        #    leader (PGID == PID). The env assignments are passed as arguments
        #    to `env` AFTER the launcher, so they reach cargo regardless of
        #    backend and no `( ... & )` subshell can run in the parent group
        #    before setsid. `child_armed`/`last_bg_pid` bracket the launch so a
        #    signal in the `&`-to-assignment window is recovered via `$!`.
        active_child_pid=""
        child_armed=1
        case "$pgroup_mode" in
            setsid)
                setsid env CARGO_TARGET_DIR="$fallback_target" \
                     CARGO_BUILD_BUILD_DIR="$fallback_target" \
                     cargo build --frozen --quiet \
                         --manifest-path "$pwd_real/Cargo.toml" \
                         --target-dir "$fallback_target" \
                         -p spawn-eval --bin spawn-eval &
                ;;
            python3)
                # R11 P2-2: catch setsid/exec failures and exit 2 so a
                # missing interpreter or broken shim is a harness fault, not
                # an uncaught OSError exit 1 that the controller would map to
                # a candidate build failure. The diagnostic write itself is
                # guarded against a closed/broken stderr.
                python3 -I -c '
import os, sys
try:
    os.setsid()
except OSError as exc:
    # R12 P2-2: with stderr closed (`2>&-`) CPython sets sys.stderr to
    # None; the write guard must not raise AttributeError past the handler
    # and leak exit 1 instead of the explicit exit 2.
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: python launcher setsid failed: %s\n" % exc)
        except Exception:
            pass
    sys.exit(2)
try:
    os.execvp(sys.argv[1], sys.argv[1:])
except OSError as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: python launcher exec failed for %s: %s\n" % (sys.argv[1], exc))
        except Exception:
            pass
    sys.exit(2)
' \
                     env CARGO_TARGET_DIR="$fallback_target" \
                     CARGO_BUILD_BUILD_DIR="$fallback_target" \
                     cargo build --frozen --quiet \
                         --manifest-path "$pwd_real/Cargo.toml" \
                         --target-dir "$fallback_target" \
                         -p spawn-eval --bin spawn-eval &
                ;;
            perl)
                # R11 P2-2: never `die` (which can surface 255/1/2 and a
                # traceback); a setsid/exec failure is an explicit exit 2.
                perl -MPOSIX -e 'POSIX::setsid() > 0 or exit 2; exec { $ARGV[0] } @ARGV; print STDERR "check-observer-eval: perl launcher exec failed: $!\n"; exit 2;' -- \
                     env CARGO_TARGET_DIR="$fallback_target" \
                     CARGO_BUILD_BUILD_DIR="$fallback_target" \
                     cargo build --frozen --quiet \
                         --manifest-path "$pwd_real/Cargo.toml" \
                         --target-dir "$fallback_target" \
                         -p spawn-eval --bin spawn-eval &
                ;;
        esac
        active_child_pid=$!
        last_bg_pid=$active_child_pid
        if wait "$active_child_pid"; then
            build_rc=0
        else
            build_rc=$?
        fi
        active_child_pid=""
        child_armed=0
        if [ "$build_rc" -ne 0 ]; then
            log_err "check-observer-eval: fallback cargo build failed for $pwd_real (rc=$build_rc)"
            exit 2
        fi

        # 4. The produced binary must be a contained non-symlink executable
        #    under the private root. Run the evaluator as a tracked background
        #    child through the same session launcher (not in the foreground)
        #    so INT/TERM cancellation is prompt on both dash and bash and its
        #    descendants share the killable group; capture and propagate its
        #    status. As at the cargo site, the launcher itself is the
        #    backgrounded command so `$!` is the group leader PID.
        if ! is_in_tree_exec_file "$fallback_target/debug/spawn-eval"; then
            log_err "check-observer-eval: fallback build did not produce an in-tree executable $fallback_target/debug/spawn-eval"
            exit 2
        fi
        # R12 P2-2: define the launch-ready marker path BEFORE spawning. Each
        # backend creates `$eval_launch_marker` only after its setsid(2)
        # succeeded and immediately before execing the evaluator (the shell
        # `>` / Python "w" / Perl ">" opens truncate any prior content). The
        # marker lives inside the run-private nonce target
        # (`.check-observer-eval.$$.<hex>`), which no other invocation reuses,
        # so no pre-delete `rm` is needed; omitting it also preserves the
        # exact two teardown `rm` invocations that the retained R10/R11
        # fault-injection drivers synchronize on and count (their shadow `rm`
        # sits first on PATH). A missing marker after `wait` proves the
        # evaluator never ran (a setsid(2) failure that makes a wrapper exit
        # 1, a helper failure, or a premature launcher exit 0) and is mapped
        # to exit 2 below.
        eval_launch_marker="$fallback_target/.eval-exec-ready"
        active_child_pid=""
        child_armed=1
        case "$pgroup_mode" in
            setsid)
                # R14 P2-2 Layer A: when `resolve_exec_helper` verified a raw-exec
                # helper, the outer `setsid` already establishes the new session
                # (setsid(2) succeeds in the setsid process before it execs the
                # helper), so launch the helper DIRECTLY instead of
                # `setsid sh -c '... exec "$@"'`. The helper writes the ready
                # marker after startup and raw-execs the ABSOLUTE evaluator
                # path via `os.execv` (no execvp shell fallback) or Perl
                # `exec { $t }`; a launch failure gets the guarded stable
                # diagnostic and `os._exit(2)`/`exit 2`. This closes the
                # dash ENOEXEC -> interpret-file-as-empty-script -> exit 0
                # path for a truncated/over-long shebang even if Layer B were
                # bypassed. The pure `setsid sh -c` chain is kept verbatim for
                # the `exec_helper_kind=""` case (no working python3/perl).
                if [ "$exec_helper_kind" = python3 ]; then
                    setsid "$exec_helper_bin" -I -c '
import os, sys
marker = sys.argv[1]
target = sys.argv[2]
try:
    with open(marker, "w") as _m:
        _m.write("ok\n")
except Exception as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: setsid exec-helper ready-marker write failed: %s\n" % exc)
            sys.stderr.flush()
        except Exception:
            pass
    os._exit(2)
try:
    os.execv(target, sys.argv[2:])
except OSError as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: failed to execute evaluator %s (%s); mapping the launch failure to exit 2\n" % (target, exc))
            sys.stderr.flush()
        except Exception:
            pass
    os._exit(2)
' "$eval_launch_marker" \
                        "$fallback_target/debug/spawn-eval" --dataset "$golden" --min-accuracy 1.0 &
                elif [ "$exec_helper_kind" = perl ]; then
                    # R17 P2-1: run the recursive shebang + ELF PT_INTERP
                    # preflight on the private fallback evaluator BEFORE the
                    # setsid Perl helper is launched. A mock evaluator whose
                    # shebang names a plain-text executable interpreter (or an
                    # ELF with a missing/bad PT_INTERP) previously reached the
                    # chain ENOEXEC -> /bin/sh retry and could return 0 after
                    # the ready marker was written. The preflight logs the
                    # stable diagnostic and returns 1; exit 2 here runs the
                    # EXIT trap that removes the private root. The Python
                    # helper branch above deliberately keeps its raw os.execv
                    # launch without a preflight (it never shell-retries and
                    # preserves the `python launcher exec failed` path).
                    if ! exec_interpreter_preflight "$fallback_target/debug/spawn-eval"; then
                        exit 2
                    fi
                    setsid "$exec_helper_bin" -e 'my $m=$ARGV[0]; my $t=$ARGV[1]; open(my $mf,">",$m) or exit 2; print {$mf} "ok\n"; close($mf) or exit 2; exec { $t } @ARGV[1..$#ARGV]; print STDERR "check-observer-eval: failed to execute evaluator $t ($!); mapping the launch failure to exit 2\n"; exit 2;' -- \
                        "$eval_launch_marker" \
                        "$fallback_target/debug/spawn-eval" --dataset "$golden" --min-accuracy 1.0 &
                else
                    # The inner `sh` writes the marker after the new session is
                    # established (setsid(2) already succeeded in the setsid
                    # process before it execs `sh`), then `shift`s past the
                    # marker argument and `exec`s the evaluator with the exact
                    # dataset arguments. If util-linux setsid itself fails in
                    # setsid(2) BEFORE execing `sh` (for example an EPERM wrapper
                    # path), the marker is never created and setsid's non-zero
                    # status is caught by the marker check below. A failed
                    # evaluator exec (bad `#!` interpreter) makes the inner sh
                    # exit 126/127 after the marker was written; the wait mapping
                    # handles that.
                    # R17 P2-1: the helperless `setsid sh -c` chain is the
                    # shape with the ENOEXEC -> /bin/sh retry hole (a
                    # plain-text interpreter or a bad ELF PT_INTERP can be
                    # retried as a shell script and return 0 after the marker
                    # is written). Run the full preflight BEFORE launching; on
                    # rejection exit 2 (EXIT trap cleans the private root) and
                    # never create the ready marker.
                    if ! exec_interpreter_preflight "$fallback_target/debug/spawn-eval"; then
                        exit 2
                    fi
                    setsid sh -c 'printf ok > "$1" 2>/dev/null || exit 2; shift; exec "$@"' _ \
                        "$eval_launch_marker" \
                        "$fallback_target/debug/spawn-eval" --dataset "$golden" --min-accuracy 1.0 &
                fi
                ;;
            python3)
                # R11 P2-2 + R12 P2-2 + R14 P2-2: fail-closed exit-2 launcher
                # with the closed-stderr-safe diagnostic guard and the ready
                # marker written after os.setsid() and before the exec. argv is
                # `['-c', marker, evaluator, --dataset, ...]`, so the
                # evaluator is sys.argv[2] and the exec argv is sys.argv[2:].
                # R14: use RAW os.execv on the ABSOLUTE evaluator path (never
                # os.execvp, whose ENOEXEC shell retry could turn a bad
                # shebang into an empty-script exit 0) and terminate with
                # os._exit(2) after flushing the guarded diagnostic so CPython
                # shutdown cannot flush a broken/closed stderr and reaped
                # status 120 (R12 P1). The legacy `python launcher exec
                # failed` substring is retained for the R11 Probe M assertions.
                python3 -I -c '
import os, sys
marker = sys.argv[1]
target = sys.argv[2]
try:
    os.setsid()
except OSError as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: python launcher setsid failed: %s\n" % exc)
            sys.stderr.flush()
        except Exception:
            pass
    os._exit(2)
try:
    with open(marker, "w") as _marker_f:
        _marker_f.write("ok\n")
except Exception as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: python launcher ready-marker write failed: %s\n" % exc)
            sys.stderr.flush()
        except Exception:
            pass
    os._exit(2)
try:
    os.execv(target, sys.argv[2:])
except OSError as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: python launcher exec failed for %s: %s; failed to execute evaluator %s (%s); mapping the launch failure to exit 2\n" % (target, exc, target, exc))
            sys.stderr.flush()
        except Exception:
            pass
    os._exit(2)
' \
                    "$eval_launch_marker" \
                    "$fallback_target/debug/spawn-eval" --dataset "$golden" --min-accuracy 1.0 &
                ;;
            perl)
                # R11 P2-2 + R12 P2-2 + R14 P2-2: explicit exit 2 on
                # setsid/marker/exec failure (never `die`). @ARGV is (marker,
                # evaluator, --dataset, ...); the marker is created after
                # setsid and `exec { $t } @ARGV[1..]` runs the evaluator with
                # its args. The diagnostic keeps the legacy `perl launcher
                # exec failed` substring (R11 Probe M) and adds the stable
                # `failed to execute evaluator ... mapping the launch failure
                # to exit 2` wording. Layer B rejects over-long shebangs
                # before this point, so the known Perl execvp ENOEXEC shell
                # fallback cannot turn a W probe into a false success.
                # R17 P2-1: this is the third fallback launch shape (the
                # session backend itself is Perl, selected when no genuine
                # setsid/python3 probe succeeded). Run the recursive shebang +
                # ELF PT_INTERP preflight before the Perl supervisor. On
                # rejection the preflight already emitted the stable
                # `failed to execute evaluator ... mapping the launch failure
                # to exit 2` line; ALSO emit the legacy `perl launcher exec
                # failed` substring that the retained R11 Probe M assertions
                # grep for, then exit 2 (the EXIT trap removes the root).
                if ! exec_interpreter_preflight "$fallback_target/debug/spawn-eval"; then
                    log_err "check-observer-eval: perl launcher exec failed: evaluator preflight rejected $fallback_target/debug/spawn-eval before launch; mapping the launch failure to exit 2"
                    exit 2
                fi
                perl -MPOSIX -e 'my $m=$ARGV[0]; my $t=$ARGV[1]; POSIX::setsid() > 0 or exit 2; open(my $mf, ">", $m) or exit 2; print {$mf} "ok\n"; close($mf) or exit 2; exec { $t } @ARGV[1..$#ARGV]; print STDERR "check-observer-eval: perl launcher exec failed: $!; failed to execute evaluator $t ($!); mapping the launch failure to exit 2\n"; exit 2;' -- \
                    "$eval_launch_marker" \
                    "$fallback_target/debug/spawn-eval" --dataset "$golden" --min-accuracy 1.0 &
                ;;
        esac
        active_child_pid=$!
        last_bg_pid=$active_child_pid
        if wait "$active_child_pid"; then
            fallback_rc=0
        else
            fallback_rc=$?
        fi
        active_child_pid=""
        child_armed=0
        # R11 P2-2: `spawn-eval` itself only ever exits 0 (suite met), 1
        # (candidate verdict: thresholds/dataset), or 2 (usage/I/O). A wait
        # status of 126/127 therefore cannot come from the evaluator: it is
        # a launcher-level exec failure (the setsid inner `sh` rejecting a
        # `#!/nonexistent/interp` shebang with 127, bash-style 126 for a
        # bad interpreter, or another launcher exec error). Log it with the
        # stable `failed to execute` wording retained for the R11 Probe M
        # assertions and map to the harness fault code 2 so the gate never
        # records a never-run evaluator as a candidate failure (rc 1) or a
        # shell 127. The python/perl launchers already convert the same
        # condition to exit 2 themselves.
        if [ "$fallback_rc" = 126 ] || [ "$fallback_rc" = 127 ]; then
            log_err "check-observer-eval: session launcher failed to execute the evaluator (launcher wait status=$fallback_rc); mapping the launch failure to exit 2"
            fallback_rc=2
        fi
        # R12 P2-2: the ready marker is the proof that the launcher reached
        # the pre-exec point. When the wait status is below 128 (a normal
        # 0/1/2 or a launcher-style 1..125) and the private root is still a
        # searchable directory but the marker is absent, the evaluator never
        # ran: e.g. a mock/fake setsid whose setsid(2) fails and which exits
        # 1 without execing (Probe P2), or a launcher that returned 0 early.
        # Map that to exit 2 as well. The 126/127 branch above already
        # logged and mapped those statuses; skip the marker diagnostic for
        # them to avoid a duplicate line. When the parent was chmoded 000
        # by the evaluator (Probe R), the `-d`/`-x` tests fail closed here
        # and the teardown helper owns the exit-2 promotion.
        if [ "$fallback_rc" -lt 128 ] \
            && [ -d "$fallback_target" ] && [ -x "$fallback_target" ] \
            && [ ! -f "$eval_launch_marker" ]; then
            log_err "check-observer-eval: session launcher never reached exec of the evaluator (ready marker $eval_launch_marker absent; wait status=$fallback_rc); mapping the launch failure to exit 2"
            fallback_rc=2
        fi
        # R12 P2-2 hardening (R12 driver Probe P1 under bash): the marker
        # proves the launcher reached the pre-exec point, but the reaped
        # status can still be an abnormal launcher/runtime code rather than
        # the evaluator's contracted 0/1/2. Concretely, with
        # `bash <this script> 2>&-` bash opens the script file on the lowest
        # free fd (2); the backgrounded python launcher inherits fd 2 as
        # that O_RDONLY script file, so `sys.stderr` is not None, the
        # guarded diagnostic write fails EBADF (caught by the launcher),
        # `sys.exit(2)` runs, and CPython's shutdown flush of the broken
        # stderr turns the reaped wait status into 120. The cargo wait site
        # already maps every non-zero build status to 2; apply the same
        # fail-closed invariant here: any status outside {0,1,2} (the
        # 126/127 and marker-absent cases were already mapped above) is a
        # launcher/harness fault, never a candidate verdict, and maps to 2
        # with the stable mapping wording. Signal deaths routed through the
        # INT/TERM traps exit via `cancel_with_signal` before this point.
        case "$fallback_rc" in
            0|1|2)
                ;;
            *)
                log_err "check-observer-eval: session launcher returned an unexpected wait status=$fallback_rc (evaluator contract exits are 0/1/2); mapping the launch failure to exit 2"
                fallback_rc=2
                ;;
        esac
        # R11 P2-3: tear down the exact private root on the normal path and
        # let a surviving root fail the controller. When the evaluator ran
        # successfully (rc 0) but cleanup could not remove the root, promote
        # the exit to 2 (harness/teardown fault); a non-zero evaluator verdict
        # (1) is preserved but the leak is still logged by the helper. The
        # EXIT trap remains for unexpected early exits/signals and is a
        # no-op here because the helper cleared `fallback_target`.
        if ! cleanup_fallback_target; then
            if [ "$fallback_rc" -eq 0 ]; then
                fallback_rc=2
            fi
        fi
        exit "$fallback_rc"
    fi
fi

log_info "check-observer-eval: pwd=$pwd_real dataset=$golden using $bin"

# R14 P2-1: preferred pinned/prebuilt launch — collapse the controller into the
# evaluator through a verified raw-exec helper with a FOREGROUND `exec` (no
# `&`, no pinned_cancel traps). The chain is controller shell -> helper
# (python3/perl) -> raw os.execv / `exec { $t }` -> $bin, so the evaluator has
# the controller's exact PID and the DEFAULT SIGINT/SIGTERM dispositions of a
# foreground gate run. This removes the POSIX async-list behavior where a
# non-interactive shell (`set +m`) forks a `"$bin" ... &` child with
# SIGINT/SIGQUIT forced to SIG_IGN (SigIgn mask 0x6 under both dash and bash);
# that ignore survives execve and made a signal-forwarded `exec sleep` wrapper
# ignore INT until the R13 KILL escalation. The helper uses the RAW execve
# family (Python `os.execv`, never `os.execvp`, so an ENOEXEC target raises
# instead of being retried through /bin/sh; Perl `exec { $t }`) and maps ANY
# target launch failure — ENOEXEC from an over-long/bad shebang (Layer B
# rejects those earlier for magic-validated paths), ENOENT for a missing
# interpreter, EACCES, or a corrupt execute-only file — to the guarded stable
# diagnostic and exit 2 via `os._exit(2)` (no CPython shutdown flush that can
# turn a closed stderr into wait status 120) or Perl `exit 2` (no die/255).
# On success the `exec` replaces this shell and never returns; the `exit 2`
# after it is an unreachable safety net against any exec-builtin return.
if [ "$exec_helper_kind" = python3 ]; then
    exec "$exec_helper_bin" -I -c '
import os, sys
target = sys.argv[1]
try:
    os.execv(target, [target] + sys.argv[2:])
except OSError as exc:
    if sys.stderr is not None:
        try:
            sys.stderr.write("check-observer-eval: failed to execute evaluator %s (%s); mapping the launch failure to exit 2\n" % (target, exc))
            sys.stderr.flush()
        except Exception:
            pass
    os._exit(2)
' "$bin" --dataset "$golden" --min-accuracy 1.0
    exit 2
elif [ "$exec_helper_kind" = perl ]; then
    # R16 P2-1/P2-2: run the recursive non-globbing shebang preflight BEFORE
    # the Perl supervisor is exec'd. A plain non-#! text interpreter, a broken
    # interpreter chain, an overlong/NUL shebang, or a literal glob-metachar
    # interpreter path is rejected here with the stable diagnostic and exit 2,
    # never entering the fork/supervisor path and never surfacing 126/127.
    if ! exec_interpreter_preflight "$bin"; then
        exit 2
    fi
    # R15 P2-3: the Perl helper runs an embedded fork+waitpid SUPERVISOR at the
    # controller PID (this `exec` collapses the controller shell into perl, so
    # the supervisor PID is the gate-facing controller PID). The supervisor
    # forwards INT/TERM to the forked evaluator child and re-raises the signal
    # on itself for exact 130/143 semantics, and maps a child wait status of
    # 126/127 (which a glibc execvp ENOEXEC -> /bin/sh retry can produce when
    # the raw `exec { $t }` image is replaced by a shell that fails) to exit 2
    # with the stable wording. The Perl code below is wrapped in a shell SINGLE
    # quote, so every Perl string uses DOUBLE quotes (no embedded `'`); the
    # leading `--` is stripped defensively from @ARGV.
    exec "$exec_helper_bin" -MPOSIX -e '
my @a = @ARGV;
shift @a if @a && $a[0] eq "--";
my $t = shift @a;
# exec with the indirect braced program passes LIST as the FULL child argv
# vector, so $t must lead the list as argv[0] (the program name). Shifting
# $t out would make the first real option (--dataset) become argv[0] and
# vanish from the evaluator option parser. This mirrors the Python branch
# os.execv(target, [target] + sys.argv[2:]) and the R13 launcher slice
# @ARGV[1..$#ARGV], whose first element is already $t. NOTE: this whole
# block is inside a shell single quote, so these comments and the Perl
# strings must never contain an apostrophe character.
my @targs = ($t, @a);
# R16 P2-3: block INT and TERM in the supervisor BEFORE fork(). A signal
# arriving in the fork-to-handler-install window is then pending (blocked)
# instead of being delivered to a DEFAULT/IGNORE disposition that could kill
# the supervisor and orphan the evaluator child. The child resets both
# dispositions to DEFAULT and restores the inherited mask before exec; the
# parent installs the forwarding handlers and only then unblocks.
my $sig_mask = POSIX::SigSet->new(POSIX::SIGINT(), POSIX::SIGTERM());
my $old_sig_mask = POSIX::SigSet->new();
POSIX::sigprocmask(POSIX::SIG_BLOCK(), $sig_mask, $old_sig_mask);
my $pid = fork();
if (!defined $pid) {
    POSIX::sigprocmask(POSIX::SIG_SETMASK(), $old_sig_mask);
    print STDERR "check-observer-eval: failed to fork evaluator supervisor for $t ($!); mapping the launch failure to exit 2\n";
    exit 2;
}
if ($pid == 0) {
    $SIG{"INT"} = "DEFAULT";
    $SIG{"TERM"} = "DEFAULT";
    POSIX::sigprocmask(POSIX::SIG_SETMASK(), $old_sig_mask);
    exec { $t } @targs or do {
        print STDERR "check-observer-eval: failed to execute evaluator $t ($!); mapping the launch failure to exit 2\n";
        POSIX::_exit(2);
    };
}
my $child = $pid;
$SIG{"INT"} = sub { kill "INT", $child; };
$SIG{"TERM"} = sub { kill "TERM", $child; };
POSIX::sigprocmask(POSIX::SIG_SETMASK(), $old_sig_mask);
my $st = -1;
while (1) {
    my $wp = waitpid($child, 0);
    if ($wp == $child) {
        $st = $?;
        last;
    }
    if ($wp == -1 && $! == POSIX::EINTR()) {
        next;
    }
    print STDERR "check-observer-eval: supervisor waitpid failed for $t ($!); mapping the launch failure to exit 2\n";
    exit 2;
}
if (POSIX::WIFSIGNALED($st)) {
    my $sig = POSIX::WTERMSIG($st);
    $SIG{"INT"} = "DEFAULT";
    $SIG{"TERM"} = "DEFAULT";
    kill $sig, $$;
    exit(128 + $sig);
}
if (POSIX::WIFEXITED($st)) {
    my $rc = POSIX::WEXITSTATUS($st);
    if ($rc == 126 || $rc == 127) {
        print STDERR "check-observer-eval: failed to execute evaluator $t (status=$rc); mapping the launch failure to exit 2\n";
        exit 2;
    }
    exit $rc;
}
print STDERR "check-observer-eval: evaluator $t ended with unknown wait status $st; mapping the launch failure to exit 2\n";
exit 2;
' -- "$bin" --dataset "$golden" --min-accuracy 1.0
    exit 2
fi

# R16 P2-1/P2-2: HELPERLESS pinned/prebuilt path (`exec_helper_kind=""` — no
# verified python3/perl candidate, e.g. a hostile/minimal environment where
# both absolute interpreters are masked or broken). The R12/R13
# tracked-background `"$bin" ... &` + `pinned_cancel` machinery is DELETED:
# a POSIX asynchronous list under the non-interactive `set +m` shell forces
# SIGINT/SIGQUIT to SIG_IGN in the background child at fork(), and that ignore
# survives execve, so a direct `exec sleep` evaluator kept INT ignored until
# the bounded KILL escalation. The new path mirrors the helper branches: first
# run the RECURSIVE `exec_interpreter_preflight` (the R15 single-hop
# `helperless_interpreter_preflight` is generalized and shared with the Perl
# branch), which walks up to four `#!` hops with glob-free token extraction and
# maps a plain-text interpreter, a broken/missing chain, an overlong/NUL
# shebang, or a literal glob-metachar path to the exact stable diagnostic and
# exit 2 BEFORE launch; then reset INT/TERM traps to DEFAULT and run the
# evaluator with a FOREGROUND `exec`. `shopt -s execfail` asks bash not to
# exit the non-interactive shell when the exec builtin fails (dash has no
# `execfail` and the `2>/dev/null || true` makes the line a no-op there); the
# guarded `set +e`/`exec`/capture/`set -e` shape is the portable backstop that
# emits the stable launch diagnostic and maps ANY residual exec failure to
# exit 2 (under dash a failed special builtin `exec` still terminates the
# shell with 127 before the guard runs, but every prescribed chain/text/glob
# rejection is already caught by the preflight -> exit 2 above). On success
# the controller shell is replaced by the evaluator at the SAME PID with the
# normal foreground SIG_DFL dispositions, so a PID-directed INT/TERM reaches
# the evaluator directly and the gate sees the exact 130/143 (Python Popen
# `-2`/`-15`) status with zero orphaned processes. ELF/Mach-O and unreadable
# execute-only candidates pass the preflight and are validated by the kernel
# exec itself.
if ! exec_interpreter_preflight "$bin"; then
    exit 2
fi
trap - INT TERM
shopt -s execfail 2>/dev/null || true
set +e
exec "$bin" --dataset "$golden" --min-accuracy 1.0
_eip_exec_rc=$?
set -e
log_err "check-observer-eval: failed to execute evaluator $bin (final exec returned status $_eip_exec_rc); mapping the launch failure to exit 2"
exit 2
