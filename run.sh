#!/usr/bin/env bash
# PR #333 (Hot Reload PR-B) Round 2: Linux verification on N252.
# Usage: bash run.sh <head sha> <base sha>
# One isolated tree, one CARGO_TARGET_DIR per tree, one PG17 cluster of its
# own (scram, its own port, a short socket dir under /tmp). No URL, password
# or token is printed: logs are scanned for the password before the end.
# Results: /data00/prb2-<sha8>/out/summary.txt, last line DONE.
set -u
head=${1:?head sha}
base=${2:?base sha}
root=/data00/prb2-${head:0:8}
out=$root/out
pgbin=/data00/pg17-drill.xf4rfE/pg17/bin
mkdir -p "$out" || exit 2
summary=$out/summary.txt
: >"$summary"
say() { printf '%s\n' "$*" >>"$summary"; }
df_kib() { df -Pk "$1" | awk 'NR==2 {print $3}'; }
say "head=$head base=$base start=$(date -u +%FT%TZ)"
say "disk_before /data00=$(df_kib /data00)KiB /=$(df_kib /)KiB"

# shellcheck disable=SC1091
source /data00/spawn-toolchain/env
export PATH=$pgbin:/data00/spawn-toolchain/opt/git-2.52.0/bin:/data00/spawn-toolchain/cargo/bin:$PATH
export CARGO_TARGET_DIR=$root/target
export CARGO_TERM_COLOR=never
# A short TMPDIR of the run's own outside HOME: an agent runner's TMPDIR is
# long (Unix socket paths) and inside the real home (tests refuse that).
TMPDIR=$(mktemp -d /tmp/prb2t.XXXXXX) || exit 2
export TMPDIR
say "tmpdir=$TMPDIR home_is_outside=$(case $TMPDIR in "$HOME"/*) echo NO ;; *) echo yes ;; esac)"
say "tools: $(cargo --version) | $(git --version) | $(postgres --version)"

# step <name> <command...>: runs it with its log in out/<name>.log.
step() {
  local name=$1
  shift
  local start=$SECONDS rc
  "$@" >"$out/$name.log" 2>&1
  rc=$?
  say "STEP $name rc=$rc secs=$((SECONDS - start))"
  return $rc
}
# tally <log>: cargo's per-binary result lines summed, and the failures named.
tally() {
  awk '/^test result:/ {p+=$4; f+=$6; i+=$8} END {printf "passed=%d failed=%d ignored=%d", p, f, i}' "$1"
}
failed_names() { grep -E '^    [a-z_:0-9]+$' "$1" | sed 's/^ *//' | sort -u | head -20; }
# suite <name> <cargo test args...>: one run, one retry when it fails.
suite() {
  local name=$1
  shift
  if step "$name" cargo test --locked "$@"; then
    say "  $name: $(tally "$out/$name.log")"
    return 0
  fi
  say "  $name: $(tally "$out/$name.log")"
  if grep -q '^error: could not compile' "$out/$name.log"; then
    grep -m3 -E '^error(\[E[0-9]+\])?:' "$out/$name.log" | sed 's/^/    COMPILE /' >>"$summary"
    return 1
  fi
  failed_names "$out/$name.log" | sed 's/^/    FAILED /' >>"$summary"
  step "$name.retry" cargo test --locked "$@"
  say "  $name.retry: $(tally "$out/$name.retry.log")"
  failed_names "$out/$name.retry.log" | sed 's/^/    FAILED /' >>"$summary"
}

# ---- tree ------------------------------------------------------------------
repo=$root/repo
rm -rf "$repo"
git init -q "$repo" && cd "$repo" || exit 2
git remote add origin https://github.com/thinkseek/spawn.git
step fetch git fetch -q origin "+refs/heads/main:refs/remotes/origin/main" \
  "+refs/pull/333/head:refs/remotes/origin/pr333" || { say "fetch failed"; say DONE; exit 1; }
got=$(git rev-parse refs/remotes/origin/pr333)
if [ "$got" != "$head" ]; then
  # GitHub's pull ref can lag a push by a minute: the branch itself.
  git fetch -q origin "+refs/heads/feat/hot-reload-pr-b-loop-leader-reload:refs/remotes/origin/pr333"
  got=$(git rev-parse refs/remotes/origin/pr333)
fi
say "pr_head=$got match=$([ "$got" = "$head" ] && echo yes || echo NO)"
[ "$got" = "$head" ] || { say DONE; exit 1; }
git checkout -q --detach "$head" || exit 2
say "merge_base=$(git merge-base HEAD origin/main) origin_main=$(git rev-parse origin/main)"
tree=$(git merge-tree --write-tree origin/main HEAD 2>/dev/null)
say "merge_tree rc=$? tree=$(printf '%s' "$tree" | head -1)"
say "diff_vs_base: $(git diff --shortstat "$base" HEAD)"
say "guard_bytes dependency_guard=$(git diff "$base" HEAD -- crates/spawn-core/tests/dependency_guard.rs | wc -c) manifests=$(git diff "$base" HEAD -- Cargo.lock '*Cargo.toml' | wc -c)"
say "added_attrs=$(git diff "$base" HEAD -- '*.rs' | grep -cE '^\+.*(unsafe |#\[allow|#\[expect|#\[ignore)')"

# ---- PG17 cluster ----------------------------------------------------------
pgdata=$root/pgdata
sock=$(mktemp -d /tmp/prb2s.XXXXXX)
pwfile=$root/pw
head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' >"$pwfile"
chmod 600 "$pwfile"
pw=$(cat "$pwfile")
port=
for p in $(seq 55410 55499); do
  ss -ltnH 2>/dev/null | awk '{print $4}' | grep -q ":$p\$" || { port=$p; break; }
done
step initdb initdb -D "$pgdata" -U rv_owner --auth=scram-sha-256 --pwfile="$pwfile" -E UTF8 --no-locale
step pg_start pg_ctl -D "$pgdata" -l "$out/postgres.log" -w -o \
  "-p $port -k $sock -c listen_addresses=127.0.0.1 -c max_connections=300" start
export PGPASSWORD=$pw PGHOST=127.0.0.1 PGPORT=$port PGUSER=rv_owner
step createdb createdb rv_prb2
say "pg: $(psql -XAtq -d rv_prb2 -c 'show server_version') port=$port max_connections=$(psql -XAtq -d rv_prb2 -c 'show max_connections') auth=$(psql -XAtq -d rv_prb2 -c "select count(*) from pg_hba_file_rules where 'scram-sha-256' = auth_method") scram rules"
PGPASSWORD=wrong-password psql -XAtq -d rv_prb2 -c 'select 1' >/dev/null 2>&1
say "wrong_password_rc=$? (2 expected)"
export SPAWN_TEST_DATABASE_URL="postgres://rv_owner:$pw@127.0.0.1:$port/rv_prb2"
urlfile=$root/test-database.url
printf '%s\n' "$SPAWN_TEST_DATABASE_URL" >"$urlfile"
chmod 600 "$urlfile"
db_state() { # leftover state on the test server, from a fresh session
  psql -XAtq -d rv_prb2 -c "select
    (select count(*) from pg_locks where locktype = 'advisory') || ' advisory locks, ' ||
    (select count(*) from pg_stat_activity where datname = 'rv_prb2' and pid <> pg_backend_pid()) || ' other backends, ' ||
    (select count(*) from pg_namespace where nspname not like 'pg\_%' and nspname not in ('public', 'information_schema')) || ' extra schemas'"
}

# ---- static gates ----------------------------------------------------------
step fetch_crates cargo fetch --locked
step fmt cargo fmt --all --check
step clippy cargo clippy --workspace --all-targets --locked -- -D warnings
grep -E '^(warning|error)' "$out/clippy.log" | sort | uniq -c | head -20 >>"$summary"
step doc_head cargo doc --workspace --no-deps --locked
say "  doc_head warnings=$(grep -c '^warning' "$out/doc_head.log")"
git worktree add -q --detach "$root/base" "$base"
(cd "$root/base" && CARGO_TARGET_DIR=$root/target-base step doc_base cargo doc --workspace --no-deps --locked)
say "  doc_base warnings=$(grep -c '^warning' "$out/doc_base.log")"
diff <(grep -A3 '^warning' "$out/doc_base.log" | grep -- '-->' | sed 's/:[0-9]*:[0-9]*$//' | sort -u) \
  <(grep -A3 '^warning' "$out/doc_head.log" | grep -- '-->' | sed 's/:[0-9]*:[0-9]*$//' | sort -u) \
  | sed 's/^/  doc_diff /' | head -20 >>"$summary"
step build_spawn cargo build --locked --bin spawn
SPAWN_BIN=$CARGO_TARGET_DIR/debug/spawn step features sh rsi/scenarios/check-features.sh
tail -3 "$out/features.log" | sed 's/^/  /' >>"$summary"

# ---- suites ----------------------------------------------------------------
suite core -p spawn-core
suite postgres -p spawn-postgres --all-targets
say "  db after postgres: $(db_state)"
suite host -p spawn-host --lib
for filter in commands::loops:: runtime:: dispatch:: config_reload:: serve::reload:: alerts:: cost:: integrate::; do
  suite "cli_${filter//:/_}" -p spawn-cli -- --test-threads=4 "$filter"
done
suite cli_serve -p spawn-cli -- --test-threads=4 serve::
say "  db after cli: $(db_state)"

# ---- stress: the two-process fencing test x20, the leader tests x5 ---------
stress() { # stress <name> <times> <cargo test args...>
  local name=$1 times=$2 ok=0 i
  shift 2
  for i in $(seq "$times"); do
    if cargo test --locked "$@" >"$out/$name.$i.log" 2>&1 && grep -q '^test result: ok' "$out/$name.$i.log"; then
      ok=$((ok + 1))
    else
      say "  $name iteration $i FAILED"
      failed_names "$out/$name.$i.log" | sed 's/^/    /' >>"$summary"
    fi
  done
  say "STRESS $name $ok/$times passed ($(tally "$out/$name.1.log") per run)"
}
stress fence_2proc 20 -p spawn-postgres --test loop_fence
say "  db after fence stress: $(db_state)"
stress loop_leader 5 -p spawn-postgres --test loop_leader
stress cli_leader 5 -p spawn-cli -- --test-threads=4 commands::loops::leader::
say "  db after stress: $(db_state)"

# ---- deploy suites ---------------------------------------------------------
step sync_units bash deploy/test-sync-units.sh
tail -1 "$out/sync_units.log" | sed 's/^/  /' >>"$summary"
# The full test-deploy E2E (a release build per deploy, about 6 minutes
# each here) runs four times at once, each in a tree and TMPDIR of its own:
# the head, origin/main as the baseline its pre-existing checks are judged
# against, and the head with each D6 fix undone (committed: the E2E deploys
# its checkout's HEAD).
e2e=no
if command -v pnpm >/dev/null 2>&1 && command -v node >/dev/null 2>&1; then
  e2e=yes
else
  say "  deploy E2E: no pnpm/node on PATH; offline part only"
  SPAWN_TEST_DEPLOY_OFFLINE_ONLY=1 step test_deploy bash deploy/test-deploy.sh
  tail -1 "$out/test_deploy.log" | sed 's/^/  /' >>"$summary"
fi
e2e_tree() { # e2e_tree <name> <commit> [<python edits file>]: a worktree for one E2E
  local tree=$root/e2e-$1
  git worktree add -q --detach "$tree" "$2" || return 1
  if [ -n "${3-}" ]; then
    (cd "$tree" && python3 -I - "$3" <<'PY' && git add -A && git -c user.name=t -c user.email=t@localhost commit -q -m "mutant $1"
import json, sys
for path, old, new in json.loads(open(sys.argv[1]).read()):
    text = open(path).read()
    if text.count(old) != 1:
        sys.exit(f"{path}: target found {text.count(old)} times")
    open(path, "w").write(text.replace(old, new))
PY
    ) >"$out/e2e-$1.apply" 2>&1 || return 1
  fi
  (cd "$tree/web" && pnpm install --frozen-lockfile) >"$out/e2e-$1.pnpm.log" 2>&1 || return 1
  printf '%s' "$tree"
}
e2e_run() { # e2e_run <name> <tree>: the E2E in the background, its status in out/e2e-<name>.rc
  local tmp
  tmp=$(mktemp -d "$TMPDIR/e2e-$1.XXXXXX")
  (cd "$2" && TMPDIR=$tmp SPAWN_DEPLOY_TEST_URL_FILE=$urlfile timeout 28800 bash deploy/test-deploy.sh \
    >"$out/e2e-$1.log" 2>&1; echo $? >"$out/e2e-$1.rc") &
}
e2e_fails() { grep '^FAIL' "$out/e2e-$1.log" 2>/dev/null | sed 's/ ([0-9]* s in all)$//' | sort -u; }
if [ "$e2e" = yes ]; then
  e2e_start=$SECONDS
  m=deploy/deploy.sh
  edits_d6a=$out/e2e-d6-no-hold.json
  printf '%s' '[["'$m'","\n  hold_landings\n","\n  true\n"],["'$m'","\nhold_landings\n","\ntrue\n"]]' >"$edits_d6a"
  edits_d6b=$out/e2e-d6-stop-drains.json
  printf '%s' '[["'$m'","  systemctl --user kill --kill-whom=main --signal=SIGKILL spawn-integrate 2>/dev/null || true\n",""]]' >"$edits_d6b"
  for spec in "head HEAD" "main origin/main" "d6-no-hold HEAD $edits_d6a" "d6-stop-drains HEAD $edits_d6b"; do
    # shellcheck disable=SC2086
    set -- $spec
    if tree=$(e2e_tree "$@"); then
      e2e_run "$1" "$tree"
    else
      say "  e2e $1: setup failed ($(tail -1 "$out/e2e-$1.apply" "$out/e2e-$1.pnpm.log" 2>/dev/null | tail -1))"
    fi
  done
  wait
  say "STEP e2e (4 at once) secs=$((SECONDS - e2e_start))"
  for name in head main d6-no-hold d6-stop-drains; do
    say "  e2e $name: rc=$(cat "$out/e2e-$name.rc" 2>/dev/null || echo none) $(grep -c '^ok' "$out/e2e-$name.log" 2>/dev/null) ok, $(grep -c '^FAIL' "$out/e2e-$name.log" 2>/dev/null) FAIL; $(grep -E '^(skip|test-deploy:)' "$out/e2e-$name.log" 2>/dev/null | tr '\n' ' ')"
  done
  say "  FAIL on head and on main (pre-existing):"
  comm -12 <(e2e_fails head) <(e2e_fails main) | sed 's/^/    /' >>"$summary"
  say "  FAIL on head only:"
  comm -23 <(e2e_fails head) <(e2e_fails main) | sed 's/^/    /' >>"$summary"
  say "  FAIL on main only:"
  comm -13 <(e2e_fails head) <(e2e_fails main) | sed 's/^/    /' >>"$summary"
fi

# ---- mutants: each fix undone must turn its test red -----------------------
# mutant <name> <python edits file> <timeout s> <cargo test args...>
mutant() {
  local name=$1 edits=$2 limit=$3
  shift 3
  if ! python3 -I - "$edits" <<'PY' >"$out/mutant.$name.apply" 2>&1; then
import json, sys
for path, old, new in json.loads(open(sys.argv[1]).read()):
    text = open(path).read()
    if text.count(old) != 1:
        sys.exit(f"{path}: target found {text.count(old)} times")
    open(path, "w").write(text.replace(old, new))
PY
    say "MUTANT $name NOOP ($(tail -1 "$out/mutant.$name.apply"))"
    git checkout -q -- .
    return
  fi
  local rc
  timeout "$limit" cargo test --locked "$@" >"$out/mutant.$name.log" 2>&1
  rc=$?
  if grep -q '^error: could not compile' "$out/mutant.$name.log"; then
    say "MUTANT $name DOES NOT COMPILE (proves nothing)"
  elif [ "$rc" = 0 ]; then
    say "MUTANT $name SURVIVED"
  else
    say "MUTANT $name killed (rc=$rc; $(failed_names "$out/mutant.$name.log" | head -3 | tr '\n' ' '))"
  fi
  git checkout -q -- .
}
edits() { # edits <name> <json>: the mutant's edit list, as a file
  printf '%s' "$2" >"$out/mutant.$1.json"
  printf '%s' "$out/mutant.$1.json"
}
m=crates/spawn-postgres/sql/schema.sql
mutant d1-no-fence-check "$(edits d1 '[["'$m'","    if v_epoch is null or v_now is distinct from v_epoch then","    if false then"]]')" 900 \
  -p spawn-postgres --test loop_fence --test loop_leader
m=crates/spawn-cli/src/commands/loops/leader.rs
mutant d2-lock-before-runtime "$(edits d2 '[["'$m'","    pub(super) runtime: R,\n","" ],["'$m'","    store: Arc<PostgresStore>,\n}","    store: Arc<PostgresStore>,\n    pub(super) runtime: R,\n}"]]')" 1500 \
  -p spawn-cli -- --test-threads=4 commands::loops::leader::
m=crates/spawn-postgres/src/loop_fence.rs
mutant d3-one-scope-per-schema "$(edits d3 '[["'$m'","format!(\"{}:{}/{}\", self.oid, self.index, self.total)","format!(\"{}:0/1\", self.oid)"]]')" 900 \
  -p spawn-postgres --test loop_leader
m=crates/spawn-postgres/src/lib.rs
mutant d1-new-connection-unfenced "$(edits d1b '[["'$m'","        match self.carried_fence()? {","        match None::<String> {"]]')" 900 \
  -p spawn-postgres --test loop_leader
m=crates/spawn-postgres/src/loop_fence.rs
mutant d4-current-schema "$(edits d4 '[["'$m'","where c.oid = to_regclass('"'"'spawn_events'"'"')","where c.relname = '"'"'spawn_events'"'"' and n.nspname = current_schema()"]]')" 900 \
  -p spawn-postgres --test loop_leader
m=crates/spawn-cli/src/commands/loops/term.rs
mutant d5-collectors-outlive-term "$(edits d5 '[["'$m'","self.stop.store(true, Ordering::SeqCst);","self.stop.store(false, Ordering::SeqCst);"]]')" 1500 \
  -p spawn-cli -- --test-threads=4 commands::loops::term::
m=crates/spawn-cli/src/commands/loops/reload.rs
mutant d7-relay-unvalidated "$(edits d7 '[["'$m'","crate::runtime::valid_relay(relay)?;","let _ = crate::runtime::valid_relay(relay);"]]')" 1500 \
  -p spawn-cli -- --test-threads=4 commands::loops::reload::
mutant m10-no-allow-list "$(edits m10 '[["'$m'","!reloadable(key) && digest","false && digest"]]')" 1500 \
  -p spawn-cli -- --test-threads=4 commands::loops::reload::
mutant m8-dispatch-deadline-kept "$(edits m8a '[["crates/spawn-cli/src/commands/loops.rs","        if bounds {\n            self.dispatch.due_now();\n        }\n",""]]')" 1500 \
  -p spawn-cli -- --test-threads=4 commands::loops::
mutant m8-disk-reading-kept "$(edits m8b '[["crates/spawn-cli/src/alerts/state.rs","            self.next_reading_ms = 0;\n",""]]')" 1500 \
  -p spawn-cli -- --test-threads=4 alerts::
m=crates/spawn-core/src/bridge/state.rs
mutant m8-prepared-relay-kept "$(edits m8c '[["'$m'","            prepared.relay = next;\n","            let _ = next;\n"],["'$m'","            prepared.launch = launch;\n","            let _ = launch;\n"]]')" 1500 \
  -p spawn-core relay_reload
mutant m9-claim-errors-end-loop "$(edits m9 '[["crates/spawn-cli/src/commands/loops/leader.rs","matches!(self, Self::Unscoped)","true"]]')" 1500 \
  -p spawn-cli -- --test-threads=4 commands::loops::leader::
# The D6 mutants ran as E2Es above: killed when the check that pins the
# undone fix fails there and not on the head.
d6_verdict() { # d6_verdict <name> <check text>
  if [ "$e2e" != yes ]; then
    say "MUTANT $1 not run (no deploy E2E)"
  elif e2e_fails "$1" | grep -qF "FAIL $2" && ! e2e_fails head | grep -qF "FAIL $2"; then
    say "MUTANT $1 killed (FAIL $2)"
  else
    say "MUTANT $1 SURVIVED or INCONCLUSIVE (rc=$(cat "$out/e2e-$1.rc" 2>/dev/null || echo none); no FAIL \"$2\" on it alone)"
  fi
}
d6_verdict d6-no-hold "held landings before the drain"
d6_verdict d6-stop-drains "the drain's bound was the whole wait: the unit's stop never drained again"
say "tree_clean_after_mutants=$([ -z "$(git status --porcelain)" ] && echo yes || echo NO)"

# ---- cleanup ---------------------------------------------------------------
say "  db at end: $(db_state)"
step pg_stop pg_ctl -D "$pgdata" -m fast -w stop
say "postgres_processes_left=$(pgrep -f -- "-D $pgdata" | wc -l)"
hits=$(grep -rlF -- "$pw" "$out" 2>/dev/null | wc -l)
say "password_in_logs=$hits files"
if [ "$hits" != 0 ]; then
  grep -rlF -- "$pw" "$out" | while read -r f; do
    python3 -I -c 'import sys; p, s = sys.argv[1], sys.argv[2]; t = open(p, errors="replace").read(); open(p, "w").write(t.replace(s, "<redacted>"))' "$f" "$pw"
  done
fi
unset PGPASSWORD SPAWN_TEST_DATABASE_URL pw
cd / || exit 2
python3 -I -c 'import shutil, sys
for p in sys.argv[1:]:
    shutil.rmtree(p, ignore_errors=True)' "$repo" "$root/base" "$root/e2e-main" "$root/e2e-d6-no-hold" "$root/e2e-d6-stop-drains" "$root/target" "$root/target-base" "$pgdata" "$sock" "$TMPDIR"
rm -f "$pwfile" "$urlfile"
say "left_in_root: $(ls "$root" | tr '\n' ' ')"
say "disk_after /data00=$(df_kib /data00)KiB /=$(df_kib /)KiB"
say "end=$(date -u +%FT%TZ)"
say DONE
