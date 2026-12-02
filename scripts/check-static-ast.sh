#!/bin/sh
# Check: syn/AST static analysis via the trusted `spawn-check` analyzer.
#
# Location note (Codex High R3 P1-1): this launcher moved from
# rsi/scenarios/check-static-ast.sh to scripts/check-static-ast.sh via
# `git mv`. It runs as a standalone / CI launcher from a candidate checkout
# until controller `spawn-check` binary packaging is wired after #408
# (which owns deploy/controller.sh and crates/spawn-cli/src/integrate/
# remote.rs; this script does not touch either).
#
# Trust boundary (Codex High R1 P1-1/P2-6, R2 P1-1/P2-2, R3 P1-2/P2-1/P2-2,
# R4 P1-1/P1-2/P2-3):
#   * ALL THREE external tools -- spawn-check, cargo, python3 -- are resolved
#     ONLY through absolute-only PATH entries whose canonical realpath does
#     not lie inside the audited CANDIDATE tree, plus controller-derived
#     spawn-check binaries and an explicit SPAWN_CHECK_BIN override that is
#     itself candidate-containment checked. A candidate's planted PATH decoy
#     (cargo/python3/spawn-check) or symlinked controller target cannot
#     hijack the gate; every resolution failure is exit 2.
#   * Controller target/ binaries must canonicalize inside the controller
#     target directory and (when controller and candidate roots differ)
#     outside the candidate root; a symlinked controller target/ dir is
#     rejected outright.
#   * Codex High R14 P1-6: every cargo subprocess (the fallback frozen build
#     and `cargo metadata`) runs with a sanitized environment: target-dir /
#     rustflags / toolchain / loader-injection variables and the
#     CARGO_TARGET_* / CARGO_UNSTABLE_* / CARGO_ENV_* / CC_* / CXX_* / AR_*
#     prefix families are unset; the four rustc-wrapper variables are
#     exported empty (cargo 1.95 env precedence neutralizes a config-file
#     rustc-wrapper); PATH is rebuilt around the pinned cargo's lexical
#     directory with candidate-excluding entries only; CARGO/RUSTC/
#     CARGO_BUILD_RUSTC pin a trusted cargo and a trusted sibling rustc; and
#     inherited CARGO_HOME/RUSTUP_HOME must be absolute and outside the
#     candidate tree.
#   * The files audited are taken from the caller's physical working directory
#     (`pwd -P`), i.e. the candidate checkout under test -- never from the
#     controller checkout. Running this script from a candidate root audits
#     `$PWD/crates/spawn-check`.
#
# Audit modes (R2 P2-2, R3 P1-2, R4 P1-2):
#   * Every production Cargo target root discovered via `cargo metadata`
#     (src/lib.rs, src/main.rs, custom [[lib]]/[[bin]] paths, src/bin/*.rs,
#     src/bin/<tool>/main.rs) is audited with `audit-lints --mode root`,
#     which requires an unconditional top-level `#![forbid(unsafe_code)]`
#     and rejects disallowed relaxations. A forbid nested in an inline mod
#     or wrapped in #[cfg_attr] does not satisfy the root marker.
#   * Every other walked src/**/*.rs file and every production target root
#     is a submodule candidate: `audit-lints --mode submodule` (relaxation
#     policy only, no root-forbid requirement).
#   * ALL target src_paths plus every src/**/*.rs and tests/**/*.rs file
#     (and custom target parent trees), with fail-closed symlink component
#     checks, are checked with `audit-tests` (test quality). The tests/
#     tree is deliberately NOT lint-audited in root mode because test
#     harness files may carry `#![allow(missing_docs)]`.
#   * crates/spawn-check/Cargo.toml is checked with `audit-manifests`.
#   * A package containing a `custom-build` target (build.rs) is a policy
#     violation and exits 1.
#
# The file walk and all analyzer invocations live in the embedded Python
# program below: explicit argv lists (no find/sort -z/xargs/word splitting),
# symlink-safe os.walk with fail-closed symlink detection, and cargo-metadata
# target discovery driven by the trusted cargo binary. Any launcher /
# traversal / analyzer-startup failure exits 2; a policy finding propagates
# the analyzer's exit 1.
set -eu

# Codex High R5 P1-1: derive this script's directory with pure POSIX shell
# parameter expansion instead of invoking `dirname` through the inherited raw
# PATH (a candidate-controlled PATH entry could plant a decoy `dirname`).
_self_dir=${0%/*}
if [ "$_self_dir" = "$0" ]; then
    _self_dir=.
fi
script_dir=$(CDPATH= cd -P -- "$_self_dir" && pwd -P)
# This launcher lives at <controller-root>/scripts/check-static-ast.sh after
# the R3 P1-1 git-mv from rsi/scenarios/ (which was two levels below the
# checkout root and therefore needed `../..`). The controller checkout is the
# parent of scripts/, matching scripts/move-check.py whose
# `script_repo_root()` is `Path(__file__).resolve().parent.parent`.
controller_root=$(CDPATH= cd -P -- "$script_dir/.." && pwd -P)
candidate_root=$(pwd -P)
cand_crate="$candidate_root/crates/spawn-check"
manifest="$cand_crate/Cargo.toml"

if [ ! -f "$manifest" ]; then
    echo "check-static-ast: candidate manifest not found: $manifest (run from the candidate repository root)" >&2
    exit 2
fi

# Resolve a small system utility (readlink) from the fixed system locations
# first and then from ABSOLUTE-only PATH entries. Never execute a bare tool
# name through the unvalidated inherited PATH (R5 P1-1).
#
# Codex High R6 P1-1: every candidate is containment-checked against the
# physical candidate root (`candidate_root=$(pwd -P)` above). The fixed
# `/usr/bin` and `/bin` seeds are skipped when their physical directory lies
# inside the candidate tree (a layout where the candidate owns those paths);
# each PATH entry is physicalized with `cd -P` so a symlinked entry directory
# cannot alias an in-candidate tool into an apparently outside entry, and
# entries equal to or below the candidate root (including symlink bins planted
# inside it) are skipped. The path-prefix test is self-contained here because
# this resolver is invoked before the later `path_is_inside` helper is defined.
#
# Codex High R7 P1-1: a lexical `[ -f ] && [ -x ]` test FOLLOWS symlinks and
# the old resolver printed the candidate pathname, so a planted
# `/tmp/extbin/readlink -> $candidate_root/evil_readlink` was returned and
# later executed through the planted path. Every accepted candidate is now
# physically canonicalized; the verified canonical target must be a
# non-symlink executable regular file whose canonical path AND canonical
# directory are outside `$_rtu_cand`; the CANONICAL target is printed.
#
# Codex High R9 P1-1: the resolver must NEVER execute an unverified candidate
# to canonicalize itself (the old `readlink -f -- "$readlink_path"`
# self-bootstrap ran a planted symlink target). Non-symlink entries are
# physicalized with pure shell parameter expansion + `cd -P` (ZERO external
# execution); a symlink is resolved ONLY through an already-verified
# canonicalizer (`$READLINK_BIN` or a fixed system seed that is itself a
# non-symlink executable with a physical parent outside the candidate root).
# With no trusted canonicalizer the symlink candidate is skipped and the
# lookup fails closed (rc1).
resolve_trusted_utility() {
    _rtu_name=$1
    _rtu_cand=$candidate_root
    # True when $1 is $2 itself or lives below $2 via a path-component prefix.
    _rtu_path_inside() {
        case "$1" in
            "$2" | "$2"/*) return 0 ;;
            *) return 1 ;;
        esac
    }
    # Print the physical canonical path of $1, or return 1 when it cannot be
    # canonicalized without executing an unverified candidate (Codex High R9
    # P1-1). Non-symlink existing entries are physicalized with pure shell
    # parameter expansion + `cd -P` (ZERO external command execution); a
    # symlink is resolved ONLY through an already-verified canonicalizer
    # (`$READLINK_BIN` or a fixed system seed that is itself a non-symlink
    # executable whose physical parent directory is outside the candidate
    # root). The symlink candidate itself is NEVER executed to canonicalize
    # itself; with no trusted canonicalizer the caller skips it.
    _rtu_canonical() {
        _rc_path=$1
        if [ ! -L "$_rc_path" ] && [ -e "$_rc_path" ]; then
            if [ -d "$_rc_path" ]; then
                (CDPATH= cd -P -- "$_rc_path" 2>/dev/null && pwd -P)
                return $?
            fi
            # Regular non-symlink file: split parent/basename lexically and
            # physicalize only the parent directory (no exec of the file).
            case "$_rc_path" in
                */*)
                    _rc_dir=${_rc_path%/*}
                    [ -z "$_rc_dir" ] && _rc_dir=/
                    _rc_base=${_rc_path##*/}
                    ;;
                *)
                    _rc_dir=.
                    _rc_base=$_rc_path
                    ;;
            esac
            if _rc_dir_real=$(CDPATH= cd -P -- "$_rc_dir" 2>/dev/null && pwd -P); then
                if [ "$_rc_dir_real" = "/" ]; then
                    printf '/%s\n' "$_rc_base"
                else
                    printf '%s/%s\n' "$_rc_dir_real" "$_rc_base"
                fi
                return 0
            fi
            return 1
        fi
        if [ -L "$_rc_path" ]; then
            if [ -n "${READLINK_BIN:-}" ] && [ -x "$READLINK_BIN" ]; then
                _rc_out=$("$READLINK_BIN" -f -- "$_rc_path" 2>/dev/null) || _rc_out=""
                if [ -n "$_rc_out" ]; then
                    printf '%s\n' "$_rc_out"
                    return 0
                fi
            fi
            for _rc_seed in /usr/bin/readlink /bin/readlink /usr/bin/realpath /bin/realpath; do
                [ ! -L "$_rc_seed" ] && [ -f "$_rc_seed" ] && [ -x "$_rc_seed" ] || continue
                _rc_seed_dir=${_rc_seed%/*}
                if ! _rc_seed_dir_real=$(CDPATH= cd -P -- "$_rc_seed_dir" 2>/dev/null && pwd -P); then
                    continue
                fi
                if _rtu_path_inside "$_rc_seed_dir_real" "$_rtu_cand"; then
                    continue
                fi
                # Codex High R10 P2-4: the seed argv depends on the seed
                # family. `readlink` takes `-f` (canonicalize all components);
                # GNU `realpath` (coreutils 8.30) has NO `-f` option and its
                # default mode already canonicalizes, so passing `-f` makes it
                # fail and the seed loop would silently skip a working
                # realpath. Branch on the seed basename and never pass `-f` to
                # a `realpath` seed.
                _rc_seed_base=${_rc_seed##*/}
                case "$_rc_seed_base" in
                    *realpath)
                        _rc_out=$("$_rc_seed" -- "$_rc_path" 2>/dev/null) || _rc_out=""
                        ;;
                    *)
                        _rc_out=$("$_rc_seed" -f -- "$_rc_path" 2>/dev/null) || _rc_out=""
                        ;;
                esac
                if [ -n "$_rc_out" ]; then
                    printf '%s\n' "$_rc_out"
                    return 0
                fi
            done
            return 1
        fi
        # Missing path (or a non-existent final component): nothing to print.
        return 1
    }
    # Validate one lexical candidate. On success prints the verified canonical
    # target (never the candidate's symlink/lexical path) and returns 0.
    _rtu_accept() {
        _ra_bin=$1
        [ -f "$_ra_bin" ] && [ -x "$_ra_bin" ] || return 1
        _ra_canon=$(_rtu_canonical "$_ra_bin") || return 1
        [ -n "$_ra_canon" ] || return 1
        # The physical target must itself be a real (non-symlink) executable
        # regular file.
        [ ! -L "$_ra_canon" ] || return 1
        [ -f "$_ra_canon" ] && [ -x "$_ra_canon" ] || return 1
        _ra_canon_dir=${_ra_canon%/*}
        # Neither the canonical binary nor its canonical directory may be
        # candidate-controlled content inside the candidate root.
        if _rtu_path_inside "$_ra_canon" "$_rtu_cand"; then
            return 1
        fi
        if _rtu_path_inside "$_ra_canon_dir" "$_rtu_cand"; then
            return 1
        fi
        # Codex High R10 P2-4: when resolving the canonicalizer itself
        # (`readlink`), the verified candidate must pass the functional
        # `-f -- /` probe. A candidate that is a real executable file outside
        # the candidate root but is broken or impersonating (exits non-zero on
        # `-f`) is rejected HERE, so the fixed-seed loop and the PATH loop
        # resume their search for a working readlink instead of adopting the
        # bad one. The post-resolution guard below is kept as defense in
        # depth for the top-level result.
        #
        # Codex High R11 (Finding 7): the probe must check BOTH the exit
        # status AND non-empty, correct stdout using the EXACT argv
        # `canonical_path` later uses (`-f -- <path>`). A silent mock that
        # does `#!/bin/sh\nexit 0` passed the old exit-code-only
        # `"$_ra_canon" -f / >/dev/null` probe, was adopted as READLINK_BIN,
        # and then made every `canonical_path` call fail on empty output
        # (or, with a mock printing garbage, return a bogus canonical path).
        # Require the root probe to print exactly `/` (command substitution
        # strips trailing newlines); anything else fails closed and resumes
        # the search.
        if [ "$_rtu_name" = "readlink" ]; then
            _rl_probe=$("$_ra_canon" -f -- / 2>/dev/null) || _rl_probe=""
            [ -n "$_rl_probe" ] || return 1
            case "$_rl_probe" in
                /) ;;
                *) return 1 ;;
            esac
        fi
        printf '%s\n' "$_ra_canon"
        return 0
    }
    for _rtu_fixed in "/usr/bin/$_rtu_name" "/bin/$_rtu_name"; do
        if [ -f "$_rtu_fixed" ] && [ -x "$_rtu_fixed" ]; then
            _rtu_fixed_dir=${_rtu_fixed%/*}
            if _rtu_fixed_dir_real=$(CDPATH= cd -P -- "$_rtu_fixed_dir" 2>/dev/null && pwd -P); then
                if _rtu_path_inside "$_rtu_fixed_dir_real" "$_rtu_cand"; then
                    continue
                fi
            fi
            if _rtu_out=$(_rtu_accept "$_rtu_fixed"); then
                printf '%s\n' "$_rtu_out"
                return 0
            fi
        fi
    done
    _rtu_saved_ifs=$IFS
    IFS=:
    for _rtu_entry in $PATH; do
        case "$_rtu_entry" in
            /*) ;;
            *) continue ;;
        esac
        # Physicalize the entry directory so symlinked PATH entries (or
        # symlinked ancestor components) cannot hide an in-candidate tool.
        if ! _rtu_dir=$(CDPATH= cd -P -- "$_rtu_entry" 2>/dev/null && pwd -P); then
            continue
        fi
        if _rtu_path_inside "$_rtu_dir" "$_rtu_cand"; then
            # The tool directory is candidate-controlled content; skip it and
            # keep looking at later PATH entries.
            continue
        fi
        _rtu_bin="$_rtu_dir/$_rtu_name"
        if _rtu_out=$(_rtu_accept "$_rtu_bin"); then
            IFS=$_rtu_saved_ifs
            printf '%s\n' "$_rtu_out"
            return 0
        fi
    done
    IFS=$_rtu_saved_ifs
    return 1
}

READLINK_BIN=""
if _rl_resolved=$(resolve_trusted_utility readlink); then
    READLINK_BIN=$_rl_resolved
fi
# Codex High R9 P1-1: the resolved canonicalizer must actually work; a
# non-functional or hostile seed is discarded so canonical_path fails closed
# instead of executing a broken/impersonating binary.
#
# Codex High R11 (Finding 7): mirror the strengthened `_rtu_accept` probe with
# the exact `canonical_path` argv (`-f -- /`) and require a non-empty stdout
# that is the genuine root resolution `/`. The old exit-code-only check let a
# silent `exit 0` mock through (rc=0, no output), after which every
# `canonical_path` call failed on empty stdout.
_rl_top_probe=""
if [ -n "$READLINK_BIN" ]; then
    _rl_top_probe=$("$READLINK_BIN" -f -- / 2>/dev/null) || _rl_top_probe=""
fi
if [ -z "$READLINK_BIN" ] || [ -z "$_rl_top_probe" ] || [ "$_rl_top_probe" != "/" ]; then
    if [ -n "$READLINK_BIN" ]; then
        echo "check-static-ast: resolved readlink '$READLINK_BIN' failed the '-f -- /' stdout probe (got ${_rl_top_probe:-<empty>}); ignoring it" >&2
    fi
    READLINK_BIN=""
fi

# Print the physical canonical path of an existing filesystem entry. With a
# verified trusted readlink its `-f` result is authoritative and any failure
# returns non-zero (no lexical fallback). Without one, directories and
# non-symlink regular files are physicalized with pure shell `cd -P` +
# parameter expansion; an unresolved symlink or missing path returns 1
# (Codex High R9 P1-1: NEVER print the lexical input as a canonical path).
canonical_path() {
    _cp_path=$1
    if [ -n "$READLINK_BIN" ]; then
        if _cp_out=$("$READLINK_BIN" -f -- "$_cp_path" 2>/dev/null) && [ -n "$_cp_out" ]; then
            printf '%s\n' "$_cp_out"
            return 0
        fi
        return 1
    fi
    if [ -d "$_cp_path" ]; then
        _cp_dir_real=$(CDPATH= cd -P -- "$_cp_path" 2>/dev/null && pwd -P) || return 1
        printf '%s\n' "$_cp_dir_real"
        return 0
    fi
    if [ ! -L "$_cp_path" ] && [ -e "$_cp_path" ]; then
        case "$_cp_path" in
            */*)
                _cp_dir=${_cp_path%/*}
                [ -z "$_cp_dir" ] && _cp_dir=/
                _cp_base=${_cp_path##*/}
                ;;
            *)
                _cp_dir=.
                _cp_base=$_cp_path
                ;;
        esac
        _cp_dir_real=$(CDPATH= cd -P -- "$_cp_dir" 2>/dev/null && pwd -P) || return 1
        if [ "$_cp_dir_real" = "/" ]; then
            printf '/%s\n' "$_cp_base"
        else
            printf '%s/%s\n' "$_cp_dir_real" "$_cp_base"
        fi
        return 0
    fi
    return 1
}

# Codex High R5 P1-2: reject a symlinked controller target tree BEFORE any
# controller binary scan and BEFORE the frozen `cargo build --target-dir`
# fallback (which would otherwise write through the symlink). The release/
# debug subdirectories are checked too when present; `target` itself is
# checked first so a symlinked parent is caught regardless of children.
for _cts_dir in \
    "$controller_root/target" \
    "$controller_root/target/release" \
    "$controller_root/target/debug"; do
    if [ -L "$_cts_dir" ]; then
        echo "check-static-ast: controller target path $_cts_dir is a symlink; refusing to scan binaries or build through it" >&2
        exit 2
    fi
done

# path_is_inside CHILD PARENT: true when canonical CHILD is PARENT itself or
# lives below PARENT (both arguments must be canonical absolute paths).
path_is_inside() {
    _inside_child=$1
    _inside_parent=$2
    [ "$_inside_child" = "$_inside_parent" ] && return 0
    case "$_inside_child" in
        "$_inside_parent"/*) return 0 ;;
        *) return 1 ;;
    esac
}

# trusted_path_lookup_tool <tool_name>
#
# Absolute-only PATH scan for an executable named <tool_name>. Empty and
# relative PATH entries are skipped (they would resolve against the
# candidate cwd). The first regular executable found is printed as its
# lexical entry path. If that executable's canonical realpath lies inside
# the candidate tree, this is an attack signal: exit 2 immediately.
# Returns 1 (without printing) when no trusted executable exists.
trusted_path_lookup_tool() {
    _tlt_name=$1
    if ! _tlt_cand_real=$(canonical_path "$candidate_root"); then
        echo "check-static-ast: cannot canonicalize candidate root $candidate_root" >&2
        return 1
    fi
    _tlt_saved_ifs=$IFS
    _tlt_saved_opts=$-
    set -f
    IFS=:
    for _tlt_entry in $PATH; do
        # Unquoted expansion is intentional: IFS=: splits PATH into entries;
        # `set -f` prevents glob expansion of entries containing `*`/`?`.
        if [ -z "$_tlt_entry" ]; then
            continue
        fi
        case "$_tlt_entry" in
            /*) ;;
            *)
                echo "check-static-ast: ignoring relative PATH entry '$_tlt_entry' for $_tlt_name" >&2
                continue
                ;;
        esac
        if ! _tlt_entry_real=$(CDPATH= cd -P -- "$_tlt_entry" 2>/dev/null && pwd -P); then
            continue
        fi
        _tlt_bin="$_tlt_entry/$_tlt_name"
        if [ ! -f "$_tlt_bin" ] || [ ! -x "$_tlt_bin" ]; then
            continue
        fi
        if ! _tlt_bin_real=$(canonical_path "$_tlt_bin"); then
            # A candidate that cannot be canonicalized fail-closes as skipped
            # here; the final resolver outcome is still non-zero if nothing
            # trusted is found (Codex High R9 P1-1).
            continue
        fi
        if path_is_inside "$_tlt_bin_real" "$_tlt_cand_real"; then
            IFS=$_tlt_saved_ifs
            case "$_tlt_saved_opts" in *f*) set -f ;; *) set +f ;; esac
            echo "check-static-ast: rejecting PATH entry '$_tlt_entry': $_tlt_name resolves inside candidate $candidate_root" >&2
            exit 2
        fi
        IFS=$_tlt_saved_ifs
        case "$_tlt_saved_opts" in *f*) set -f ;; *) set +f ;; esac
        printf '%s\n' "$_tlt_bin"
        return 0
    done
    IFS=$_tlt_saved_ifs
    case "$_tlt_saved_opts" in *f*) set -f ;; *) set +f ;; esac
    return 1
}

# validate_controller_bin <bin_path>
#
# Validate a spawn-check binary derived from the controller checkout.
# Prints the lexical bin path on success and returns 0; returns 1 when the
# path is not an existing executable (caller may try the next candidate).
# Any containment violation is a hard startup failure (exit 2).
validate_controller_bin() {
    _vcb_bin=$1
    if [ ! -f "$_vcb_bin" ] || [ ! -x "$_vcb_bin" ]; then
        return 1
    fi
    if [ -L "$controller_root/target" ]; then
        echo "check-static-ast: controller target directory $controller_root/target is a symlink" >&2
        exit 2
    fi
    if ! _vcb_bin_real=$(canonical_path "$_vcb_bin"); then
        echo "check-static-ast: cannot canonicalize controller binary $_vcb_bin" >&2
        return 1
    fi
    if ! _vcb_target_real=$(canonical_path "$controller_root/target"); then
        echo "check-static-ast: cannot canonicalize controller target $controller_root/target" >&2
        return 1
    fi
    if ! path_is_inside "$_vcb_bin_real" "$_vcb_target_real"; then
        echo "check-static-ast: controller binary $_vcb_bin resolves outside controller target ($_vcb_target_real)" >&2
        exit 2
    fi
    if ! _vcb_cand_real=$(canonical_path "$candidate_root"); then
        echo "check-static-ast: cannot canonicalize candidate root $candidate_root" >&2
        return 1
    fi
    if ! _vcb_ctrl_real=$(canonical_path "$controller_root"); then
        echo "check-static-ast: cannot canonicalize controller root $controller_root" >&2
        return 1
    fi
    if [ "$_vcb_cand_real" != "$_vcb_ctrl_real" ] \
        && path_is_inside "$_vcb_bin_real" "$_vcb_cand_real"; then
        echo "check-static-ast: controller binary $_vcb_bin resolves inside candidate $candidate_root" >&2
        exit 2
    fi
    printf '%s\n' "$_vcb_bin"
    return 0
}

# ===========================================================================
# Codex High R14 P1-6: sanitized environment for the trusted cargo build
# fallback and for `cargo metadata`.
#
# The resolved CARGO_BIN is a lexical PATH entry (on the gate host it is a
# rustup proxy symlink whose dispatch depends on the argv[0] basename, so the
# lexical spelling must be preserved rather than canonicalized). Before any
# cargo subprocess we:
#   * rebuild PATH around the pinned cargo's lexical directory, keeping only
#     non-empty absolute existing directories whose canonical path is outside
#     the candidate tree (dedup by canonical path);
#   * resolve a trusted rustc in that cargo directory / on the sanitized PATH;
#   * reject relative or candidate-inside CARGO_HOME / RUSTUP_HOME;
#   * in the main flow, unset the blocklist/prefix env families and export
#     PATH/CARGO/RUSTC/CARGO_BUILD_RUSTC plus empty rustc-wrapper knobs.
# Every resolution failure exits 2 (startup fault), never a verdict code.
# ===========================================================================

# r14_list_contains <item> <newline-separated list>
# POSIX membership test used for canonical-path dedup.
r14_list_contains() {
    _rlc_item=$1
    _rlc_list=$2
    _rlc_saved_ifs=$IFS
    IFS='
'
    for _rlc_entry in $_rlc_list; do
        if [ "$_rlc_entry" = "$_rlc_item" ]; then
            IFS=$_rlc_saved_ifs
            return 0
        fi
    done
    IFS=$_rlc_saved_ifs
    return 1
}

# r14_build_trusted_path <candidate_real> <cargo_bin>
# Prints the sanitized PATH (colon-joined). Returns 0 on success; returns 2
# when the pinned cargo directory canonicalizes inside the candidate.
r14_build_trusted_path() {
    _btp_cand_real=$1
    _btp_cargo_bin=$2
    _btp_cargo_dir=${_btp_cargo_bin%/*}
    if [ "$_btp_cargo_dir" = "$_btp_cargo_bin" ] || [ -z "$_btp_cargo_dir" ]; then
        _btp_cargo_dir=.
    fi
    if ! _btp_cargo_dir_real=$(CDPATH= cd -P -- "$_btp_cargo_dir" 2>/dev/null && pwd -P); then
        echo "check-static-ast: cannot canonicalize pinned cargo directory $_btp_cargo_dir" >&2
        return 2
    fi
    if path_is_inside "$_btp_cargo_dir_real" "$_btp_cand_real"; then
        echo "check-static-ast: pinned cargo directory $_btp_cargo_dir resolves inside candidate $_btp_cand_real" >&2
        return 2
    fi
    _btp_out=$_btp_cargo_dir
    _btp_seen=$_btp_cargo_dir_real
    _btp_saved_ifs=$IFS
    _btp_saved_opts=$-
    set -f
    IFS=:
    for _btp_entry in $PATH; do
        # Unquoted expansion is intentional: IFS=: splits PATH; `set -f`
        # prevents glob expansion of entries containing `*`/`?`.
        if [ -z "$_btp_entry" ]; then
            continue
        fi
        case "$_btp_entry" in
            /*) ;;
            *) continue ;;
        esac
        if ! _btp_entry_real=$(CDPATH= cd -P -- "$_btp_entry" 2>/dev/null && pwd -P); then
            continue
        fi
        if path_is_inside "$_btp_entry_real" "$_btp_cand_real"; then
            # Candidate-contained PATH directory (incl. a symlink into the
            # candidate): drop it so a planted rustc/linker cannot win.
            continue
        fi
        if r14_list_contains "$_btp_entry_real" "$_btp_seen"; then
            continue
        fi
        _btp_seen=$(printf '%s\n%s' "$_btp_seen" "$_btp_entry_real")
        _btp_out=$_btp_out:$_btp_entry
    done
    IFS=$_btp_saved_ifs
    case "$_btp_saved_opts" in *f*) set -f ;; *) set +f ;; esac
    printf '%s\n' "$_btp_out"
    return 0
}

# r14_resolve_trusted_rustc <cargo_bin> <trusted_path> <candidate_real>
# Prints the lexical path of a trusted executable rustc: first the directory
# of the pinned cargo (rustup proxy sibling spelling), then each directory on
# the sanitized PATH. Candidate-contained rustc realpaths are skipped.
# Returns 1 (no output) when no trusted rustc exists.
r14_resolve_trusted_rustc() {
    _rtr_cargo_bin=$1
    _rtr_path=$2
    _rtr_cand_real=$3
    _rtr_cargo_dir=${_rtr_cargo_bin%/*}
    if [ "$_rtr_cargo_dir" = "$_rtr_cargo_bin" ] || [ -z "$_rtr_cargo_dir" ]; then
        _rtr_cargo_dir=.
    fi
    _rtr_dirs=$_rtr_cargo_dir
    _rtr_saved_ifs=$IFS
    _rtr_saved_opts=$-
    set -f
    IFS=:
    for _rtr_entry in $_rtr_path; do
        [ -z "$_rtr_entry" ] && continue
        _rtr_dirs=$(printf '%s\n%s' "$_rtr_dirs" "$_rtr_entry")
    done
    IFS=$_rtr_saved_ifs
    case "$_rtr_saved_opts" in *f*) set -f ;; *) set +f ;; esac
    _rtr_seen=""
    IFS='
'
    for _rtr_dir in $_rtr_dirs; do
        [ -z "$_rtr_dir" ] && continue
        if r14_list_contains "$_rtr_dir" "$_rtr_seen"; then
            continue
        fi
        if [ -z "$_rtr_seen" ]; then
            _rtr_seen=$_rtr_dir
        else
            _rtr_seen=$(printf '%s\n%s' "$_rtr_seen" "$_rtr_dir")
        fi
        _rtr_rustc=$_rtr_dir/rustc
        if [ ! -f "$_rtr_rustc" ] || [ ! -x "$_rtr_rustc" ]; then
            continue
        fi
        if ! _rtr_rustc_real=$(canonical_path "$_rtr_rustc"); then
            continue
        fi
        if path_is_inside "$_rtr_rustc_real" "$_rtr_cand_real"; then
            continue
        fi
        printf '%s\n' "$_rtr_rustc"
        return 0
    done
    IFS=$_rtr_saved_ifs
    echo "check-static-ast: trusted rustc not found next to pinned cargo ($_rtr_cargo_dir) or on the sanitized PATH; refusing the pinned build" >&2
    return 1
}

# r14_validate_trusted_tool_homes <candidate_real>
# CARGO_HOME/RUSTUP_HOME, when set, must be absolute and canonicalize outside
# the candidate tree (a candidate-controlled home could supply cargo config,
# a rustc wrapper, or toolchains). Returns 2 on violation.
r14_validate_trusted_tool_homes() {
    _rth_cand_real=$1
    for _rth_name in CARGO_HOME RUSTUP_HOME; do
        eval "_rth_value=\${$_rth_name:-}"
        if [ -z "$_rth_value" ]; then
            continue
        fi
        case "$_rth_value" in
            /*) ;;
            *)
                echo "check-static-ast: $_rth_name=$_rth_value must be an absolute path for the trusted build" >&2
                return 2
                ;;
        esac
        if ! _rth_real=$(canonical_path "$_rth_value"); then
            echo "check-static-ast: cannot canonicalize $_rth_name=$_rth_value" >&2
            return 2
        fi
        if path_is_inside "$_rth_real" "$_rth_cand_real"; then
            echo "check-static-ast: $_rth_name=$_rth_value resolves inside candidate $_rth_cand_real; a candidate-controlled cargo/rustup home is never trusted" >&2
            return 2
        fi
    done
    return 0
}

# Resolve the trusted cargo and python3 interpreters FIRST: the frozen build
# below needs cargo, and the embedded audit needs the isolated python.
if ! CARGO_BIN=$(trusted_path_lookup_tool cargo); then
    echo "check-static-ast: no trusted cargo executable found on absolute PATH entries outside the candidate repository" >&2
    exit 2
fi
if ! PYTHON_BIN=$(trusted_path_lookup_tool python3); then
    echo "check-static-ast: no trusted python3 executable found on absolute PATH entries outside the candidate repository" >&2
    exit 2
fi

# Codex High R14 P1-6: derive the sanitized tool environment before any
# resolver step that may spawn the fallback cargo build (resolve_bin below).
if ! CANDIDATE_ROOT_REAL=$(canonical_path "$candidate_root"); then
    echo "check-static-ast: cannot canonicalize candidate root $candidate_root" >&2
    exit 2
fi
if ! TRUSTED_PATH=$(r14_build_trusted_path "$CANDIDATE_ROOT_REAL" "$CARGO_BIN"); then
    exit 2
fi
if ! RUSTC_BIN=$(r14_resolve_trusted_rustc "$CARGO_BIN" "$TRUSTED_PATH" "$CANDIDATE_ROOT_REAL"); then
    exit 2
fi
if ! r14_validate_trusted_tool_homes "$CANDIDATE_ROOT_REAL"; then
    exit 2
fi
# Remove the blocklisted exact names and the prefix families from the exported
# environment. Enumerate the current names through the trusted isolated python
# (POSIX sh has no env-name builtin); names are POSIX identifiers here.
_r14_env_names=$("$PYTHON_BIN" -I -c 'import os, sys; sys.stdout.write("\n".join(os.environ))')
for _r14_env_name in $_r14_env_names; do
    case "$_r14_env_name" in
        CARGO_TARGET_DIR|CARGO_BUILD_TARGET_DIR|CARGO_BUILD_BUILD_DIR|\
        RUSTFLAGS|CARGO_BUILD_RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|\
        RUSTDOC|RUSTDOCFLAGS|CARGO_BUILD_RUSTDOC|CARGO_BUILD_RUSTDOCFLAGS|\
        RUSTUP_TOOLCHAIN|\
        CC|CXX|AR|LD|LINKER|HOST_CC|TARGET_CC|\
        LD_PRELOAD|LD_LIBRARY_PATH|DYLD_INSERT_LIBRARIES|DYLD_LIBRARY_PATH|\
        RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|CARGO_BUILD_RUSTC_WRAPPER|CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER)
            unset "$_r14_env_name"
            ;;
        CARGO_TARGET_*|CARGO_UNSTABLE_*|CARGO_ENV_*|CC_*|CXX_*|AR_*)
            unset "$_r14_env_name"
            ;;
    esac
done
# Pin the trusted toolchain and rebuild PATH around it. The four wrapper
# variables are exported EMPTY: cargo 1.95 gives an explicitly-set empty
# environment variable precedence over build.rustc-wrapper in any
# .cargo/config.toml (verified empirically with the 1.95.0 toolchain), so a
# candidate/inherited config wrapper cannot intercept the build.
export PATH="$TRUSTED_PATH"
export CARGO="$CARGO_BIN"
export RUSTC="$RUSTC_BIN"
export CARGO_BUILD_RUSTC="$RUSTC_BIN"
RUSTC_WRAPPER=
RUSTC_WORKSPACE_WRAPPER=
CARGO_BUILD_RUSTC_WRAPPER=
CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=
export RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER
echo "check-static-ast: using trusted rustc $RUSTC_BIN with sanitized PATH"

# Resolve the trusted analyzer controller-side. A set-but-invalid
# SPAWN_CHECK_BIN is an operator misconfiguration and fails closed (exit 2)
# rather than silently falling through to another binary. A PATH entry whose
# spawn-check resolves inside the candidate tree is an attack signal and also
# fails closed inside trusted_path_lookup_tool.
resolve_bin() {
    # 1) Explicit operator override. `${SPAWN_CHECK_BIN+set}` is `set` even
    #    when the variable is empty, so an empty override is rejected.
    if [ "${SPAWN_CHECK_BIN+set}" = "set" ]; then
        if [ -z "$SPAWN_CHECK_BIN" ]; then
            echo "check-static-ast: SPAWN_CHECK_BIN is set but empty" >&2
            exit 2
        fi
        if [ ! -f "$SPAWN_CHECK_BIN" ] || [ ! -x "$SPAWN_CHECK_BIN" ]; then
            echo "check-static-ast: SPAWN_CHECK_BIN=$SPAWN_CHECK_BIN is not an existing executable file" >&2
            exit 2
        fi
        if ! _override_real=$(canonical_path "$SPAWN_CHECK_BIN"); then
            echo "check-static-ast: cannot canonicalize SPAWN_CHECK_BIN=$SPAWN_CHECK_BIN; refusing" >&2
            exit 2
        fi
        if ! _cand_real=$(canonical_path "$candidate_root"); then
            echo "check-static-ast: cannot canonicalize candidate root $candidate_root" >&2
            exit 2
        fi
        if path_is_inside "$_override_real" "$_cand_real"; then
            echo "check-static-ast: refusing SPAWN_CHECK_BIN=$SPAWN_CHECK_BIN (resolves inside candidate $candidate_root)" >&2
            exit 2
        fi
        printf '%s\n' "$SPAWN_CHECK_BIN"
        return 0
    fi

    # 2) Controller-built binaries derived from this script's own location,
    #    each validated for target/ containment and candidate exclusion.
    for _ctrl_bin in \
        "$controller_root/target/release/spawn-check" \
        "$controller_root/target/debug/spawn-check"; do
        if [ -e "$_ctrl_bin" ] || [ -L "$_ctrl_bin" ]; then
            # Codex High R5 P1-2: an existing controller binary that fails
            # validation is a hard failure in the MAIN shell.
            # `validate_controller_bin` may `exit 2` internally, but when it
            # runs inside the `$(...)` command substitution that exit only
            # terminates the subshell and the failure would be swallowed by
            # the `if`; re-raise exit 2 here instead of falling through to
            # PATH lookup or a rebuild.
            if _validated=$(validate_controller_bin "$_ctrl_bin"); then
                printf '%s\n' "$_validated"
                return 0
            fi
            echo "check-static-ast: controller binary $_ctrl_bin exists but failed validation; refusing PATH fallback or rebuild" >&2
            exit 2
        fi
    done

    # 3) Manual trusted PATH scan (absolute entries only, candidate-excluding).
    if _path_bin=$(trusted_path_lookup_tool spawn-check); then
        printf '%s\n' "$_path_bin"
        return 0
    fi

    # 4) Last resort: a frozen build inside the trusted controller root using
    #    the trusted cargo. The main shell already exported the R14 P1-6
    #    sanitized environment (blocklist/prefix unset, wrappers empty,
    #    PATH/CARGO/RUSTC pinned); the target-dir unsets below are retained as
    #    defense in depth so the output lands in the validated controller target.
    echo "check-static-ast: building trusted spawn-check via $CARGO_BIN build --frozen in $controller_root" >&2
    (
        cd "$controller_root" || exit 2
        unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR
        exec "$CARGO_BIN" build --frozen --quiet \
            --manifest-path "$controller_root/Cargo.toml" \
            --target-dir "$controller_root/target" \
            -p spawn-check --bin spawn-check
    )
    _built="$controller_root/target/debug/spawn-check"
    if _built_validated=$(validate_controller_bin "$_built"); then
        printf '%s\n' "$_built_validated"
        return 0
    fi
    echo "check-static-ast: trusted build did not produce a valid controller-contained executable $_built" >&2
    exit 2
}

BIN=$(resolve_bin) || exit 2
echo "check-static-ast: candidate root $candidate_root"
echo "check-static-ast: using analyzer $BIN (controller $controller_root)"
echo "check-static-ast: using cargo $CARGO_BIN and python $PYTHON_BIN"

exec "$PYTHON_BIN" -I - "$BIN" "$CARGO_BIN" "$controller_root" "$candidate_root" <<'PY'
"""Symlink-safe, metadata-driven AST audit launcher (Codex High R4 P1-2).

argv: bin_path cargo_bin controller_root candidate_root. All paths are passed
as explicit argv elements; every analyzer invocation uses an explicit argument
list so whitespace or unusual characters in file names are immune to shell
splitting.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys

bin_path = sys.argv[1]
cargo_bin = sys.argv[2]
controller_root = os.path.realpath(sys.argv[3])
candidate_root = os.path.realpath(sys.argv[4])
cand_crate = os.path.join(candidate_root, "crates", "spawn-check")
manifest = os.path.join(cand_crate, "Cargo.toml")
cand_crate_real = os.path.realpath(cand_crate)

PRODUCTION_KINDS = {
    "lib",
    "rlib",
    "dylib",
    "cdylib",
    "staticlib",
    "proc-macro",
    "bin",
}
NON_PROD_KINDS = {"test", "example", "bench"}

# Codex High R14 P1-6: the shell wrapper already exports a sanitized
# environment to this interpreter; this repeats the policy in-process so the
# `cargo metadata` subprocess is pinned and stripped even if the embedded
# driver is reused directly. The lists mirror scripts/move-check.py and the
# shell sanitization block above.
_BLOCKED_EXACT_ENV = {
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    "RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTDOC",
    "RUSTDOCFLAGS",
    "CARGO_BUILD_RUSTDOC",
    "CARGO_BUILD_RUSTDOCFLAGS",
    # Codex High R15 F6: never let a caller rustup toolchain override the
    # controller root's rust-toolchain.toml pin for the metadata subprocess.
    "RUSTUP_TOOLCHAIN",
    "CC",
    "CXX",
    "AR",
    "LD",
    "LINKER",
    "HOST_CC",
    "TARGET_CC",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
}
_BLOCKED_ENV_PREFIXES = (
    "CARGO_TARGET_",
    "CARGO_UNSTABLE_",
    "CARGO_ENV_",
    "CC_",
    "CXX_",
    "AR_",
)
_EMPTY_WRAPPER_ENV = (
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
)


def sanitized_cargo_env() -> dict[str, str]:
    """Return the stripped/pinned environment for a trusted cargo subprocess."""
    env: dict[str, str] = {}
    for key, value in os.environ.items():
        if key in _BLOCKED_EXACT_ENV:
            continue
        if any(key.startswith(prefix) for prefix in _BLOCKED_ENV_PREFIXES):
            continue
        env[key] = value
    env["CARGO"] = cargo_bin
    # RUSTC / CARGO_BUILD_RUSTC are exported by the shell wrapper pointing at
    # the resolved trusted rustc; re-pin them from the inherited values when
    # present so the policy is explicit.
    if os.environ.get("RUSTC"):
        env["RUSTC"] = os.environ["RUSTC"]
    if os.environ.get("CARGO_BUILD_RUSTC"):
        env["CARGO_BUILD_RUSTC"] = os.environ["CARGO_BUILD_RUSTC"]
    for wrapper_name in _EMPTY_WRAPPER_ENV:
        env[wrapper_name] = ""
    return env


METADATA_ENV = sanitized_cargo_env()


def fail(message: str, code: int = 2) -> "None":
    print(f"check-static-ast: {message}", file=sys.stderr)
    sys.exit(code)


def inside_crate(real_path: str) -> bool:
    return real_path == cand_crate_real or real_path.startswith(
        cand_crate_real + os.sep
    )


def check_no_symlink_components(abs_path: str) -> None:
    """Reject any symlink along candidate_root -> abs_path components."""
    ap = os.path.abspath(abs_path)
    try:
        rel = os.path.relpath(ap, candidate_root)
    except ValueError:
        fail(f"path {ap} is outside candidate root {candidate_root}")
    cur = candidate_root
    for part in rel.split(os.sep):
        if not part or part == ".":
            continue
        cur = os.path.join(cur, part)
        if os.path.islink(cur):
            fail(f"symlink path component in audited tree: {cur}")


def check_in_crate_non_symlink(path: str) -> str:
    """Validate a Rust path: no symlink component and realpath inside crate."""
    ap = os.path.abspath(path)
    real = os.path.realpath(ap)
    if not inside_crate(real):
        fail(f"Rust path {path!r} resolves outside the candidate crate ({real})")
    rel = os.path.relpath(ap, candidate_root)
    cur = candidate_root
    for part in rel.split(os.sep):
        if not part or part == ".":
            continue
        cur = os.path.join(cur, part)
        if os.path.islink(cur):
            fail(f"symlinked path component forbidden inside candidate crate: {cur}")
    if os.path.islink(ap):
        fail(f"symlinked Rust path forbidden inside candidate crate: {ap}")
    return ap


# 1) Trust the three anchor paths themselves: crates/, the spawn-check crate
#    dir, and its Cargo.toml must have zero symlink components.
for anchor in (
    os.path.join(candidate_root, "crates"),
    cand_crate,
    manifest,
):
    check_no_symlink_components(anchor)

if not os.path.isdir(cand_crate_real):
    fail(f"candidate crate directory not found: {cand_crate}")
if not os.path.isfile(manifest):
    fail(f"candidate manifest not found: {manifest}")

# 2) Cargo metadata via the shell-resolved trusted cargo binary. Offline
#    first; retry online only if the offline resolution fails (e.g. a warm
#    cache missing an index entry).
metadata_proc: subprocess.CompletedProcess[str] | None = None
for offline in (True, False):
    cmd = [
        cargo_bin,
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--manifest-path",
        manifest,
    ]
    if offline:
        cmd.append("--offline")
    try:
        metadata_proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            check=False,
            env=METADATA_ENV,
            cwd=controller_root,
        )
    except OSError as exc:
        fail(f"failed to launch trusted cargo {cargo_bin!r}: {exc}")
    if metadata_proc.returncode == 0:
        break

assert metadata_proc is not None
if metadata_proc.returncode != 0:
    detail = (metadata_proc.stderr or metadata_proc.stdout or "").strip()
    fail(f"cargo metadata failed for {manifest}: {detail}")

try:
    metadata = json.loads(metadata_proc.stdout)
except json.JSONDecodeError as exc:
    fail(f"cargo metadata returned invalid JSON: {exc}")

manifest_real = os.path.realpath(manifest)
package = None
for pkg in metadata.get("packages", []):
    if os.path.realpath(pkg.get("manifest_path", "")) == manifest_real:
        package = pkg
        break
if package is None:
    packages = metadata.get("packages", [])
    if len(packages) == 1:
        package = packages[0]
    else:
        fail(
            "cargo metadata did not return the package for "
            f"{manifest} ({len(packages)} packages)"
        )

# 3) A custom-build script target (build.rs) is a policy violation: this gate
#    audits the spawn-check crate itself, which must not gain a build script.
for target in package.get("targets", []):
    kinds = set(target.get("kind", []))
    if "custom-build" in kinds:
        fail(
            "policy violation: package contains custom-build script target "
            f"{target.get('name', '?')!r} ({target.get('src_path', '')})",
            code=1,
        )

# 4) Classify EVERY Cargo target. Production roots drive root lint mode; all
#    target src_paths join the test-audit set; target parent directories
#    expand the symlink-fail-closed walks so sibling modules (e.g.
#    tools/helper.rs next to tools/main.rs) are covered.
root_files: list[str] = []
root_real_seen: set[str] = set()
all_target_rs: list[str] = []
prod_walk_roots: list[str] = []
test_only_walk_roots: list[str] = []


def add_walk_root(roots: list[str], directory: str) -> None:
    checked = check_in_crate_non_symlink(directory)
    if checked not in roots:
        roots.append(checked)


# Mandatory standard walk roots. A symlinked src/ or tests/ is a hard failure
# (exit 2) -- never silently skipped or entered.
src_dir = os.path.join(cand_crate, "src")
tests_dir = os.path.join(cand_crate, "tests")
if os.path.lexists(src_dir):
    if os.path.islink(src_dir):
        fail(f"symlinked walk root {src_dir} is forbidden inside candidate crate")
    add_walk_root(prod_walk_roots, src_dir)
if os.path.lexists(tests_dir):
    if os.path.islink(tests_dir):
        fail(f"symlinked walk root {tests_dir} is forbidden inside candidate crate")
    add_walk_root(test_only_walk_roots, tests_dir)

for target in package.get("targets", []):
    kinds = set(target.get("kind", []))
    src_path = target.get("src_path", "")
    target_name = target.get("name", "?")
    if not src_path.endswith(".rs"):
        fail(f"target {target_name!r} has non-Rust src_path {src_path!r}")
    src_checked = check_in_crate_non_symlink(src_path)
    if not os.path.isfile(src_checked):
        fail(
            f"target {target_name!r} src_path is not a regular file: {src_path!r}"
        )
    all_target_rs.append(src_checked)
    src_real = os.path.realpath(src_checked)

    is_production = bool(kinds & PRODUCTION_KINDS)
    is_testish = bool(kinds & NON_PROD_KINDS)

    if is_production and src_real not in root_real_seen:
        root_real_seen.add(src_real)
        root_files.append(src_checked)

    bucket = prod_walk_roots if is_production else test_only_walk_roots
    parent = os.path.dirname(src_checked)
    covered = any(
        parent == root or parent.startswith(root + os.sep) for root in bucket
    )
    if not covered:
        add_walk_root(bucket, parent)

    # Crate-root `<stem>.rs` target with a sibling `<stem>/` module directory
    # (e.g. `tools.rs` + `tools/helper.rs`): walk the companion directory.
    if parent == cand_crate:
        stem = os.path.splitext(os.path.basename(src_checked))[0]
        companion = os.path.join(cand_crate, stem)
        if os.path.isdir(companion) and not os.path.islink(companion):
            add_walk_root(bucket, companion)

if not root_files:
    fail(
        "cargo metadata reports zero production targets for package "
        f"{package.get('name', '?')!r}"
    )
root_files.sort()

# 5) Symlink-fail-closed tree walks. os.walk(followlinks=False) never
#    descends symlinked directories; we additionally reject any symlinked
#    directory entry and any symlink/non-regular .rs entry with exit 2.
def walk_error(exc: OSError) -> "None":
    fail(f"directory traversal error under {cand_crate}: {exc}")


def walk_rs_tree(walk_root: str) -> list[str]:
    check_in_crate_non_symlink(walk_root)
    collected: list[str] = []
    for dirpath, dirnames, filenames in os.walk(
        walk_root, followlinks=False, onerror=walk_error
    ):
        for d in list(dirnames):
            dpath = os.path.join(dirpath, d)
            if os.path.islink(dpath):
                fail(
                    f"symlinked directory {dpath} is forbidden inside candidate crate"
                )
        for name in filenames:
            if not name.endswith(".rs"):
                continue
            fpath = os.path.join(dirpath, name)
            if os.path.islink(fpath) or not os.path.isfile(fpath):
                fail(
                    "symlinked or non-regular Rust file "
                    f"{fpath} is forbidden inside candidate crate"
                )
            collected.append(check_in_crate_non_symlink(fpath))
    return collected


src_rs = sorted(
    {path for root in prod_walk_roots for path in walk_rs_tree(root)}
)
test_rs = sorted(
    {path for root in test_only_walk_roots for path in walk_rs_tree(root)}
)

test_audit_files = sorted(set(all_target_rs) | set(src_rs) | set(test_rs))
# Root target files are audited in root mode; everything else under the
# production walks (plus any production target path not already seen as a
# root realpath) is a submodule.
submodule_files = sorted(
    {
        path
        for path in src_rs
        if os.path.realpath(path) not in root_real_seen
    }
    | {
        path
        for path in root_files
        if os.path.realpath(path) not in root_real_seen
    }
)

print(
    "check-static-ast: "
    f"{len(test_audit_files)} test-audit files, {len(root_files)} root "
    f"target roots, {len(submodule_files)} submodule files"
)

# 6) Run each analyzer phase with explicit argv lists. Policy failure (child
#    exit 1) propagates as 1; any other non-zero child status (crash / usage
#    error) is a launcher/analyzer fault and maps to 2.
def run_phase(args: list[str], label: str) -> "None":
    try:
        proc = subprocess.run([bin_path, *args], check=False)
    except OSError as exc:
        fail(f"failed to launch analyzer {bin_path!r} for {label}: {exc}")
    if proc.returncode == 0:
        return
    if proc.returncode == 1:
        sys.exit(1)
    print(
        f"check-static-ast: {label} analyzer exited with status {proc.returncode}",
        file=sys.stderr,
    )
    sys.exit(2)


if test_audit_files:
    run_phase(["audit-tests", *test_audit_files], "audit-tests")
else:
    fail("no Rust files found for test audit")

run_phase(["audit-lints", "--mode", "root", *root_files], "root lint audit")

if submodule_files:
    run_phase(
        ["audit-lints", "--mode", "submodule", *submodule_files],
        "submodule lint audit",
    )

run_phase(["audit-manifests", manifest], "manifest audit")

print("check-static-ast: OK")
PY
