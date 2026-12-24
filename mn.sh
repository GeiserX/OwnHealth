# mn.sh <version>...: here, or a commit. One runner, statistics on, compiler on and off, two sizes, 6 repeats of each.
set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; rc=0; A=$OWNHEALTH_TEST_ADMIN_URL
for s in "$@"; do d=$new; [ $s = here ] || { d=/tmp/$s; git fetch -q --depth 1 origin $s && git worktree add -q $d $s || exit 1; }
  mkdir -p $d/server/static; cp reps_main.rs $d/server/crates/ownhealth-api/tests/zz_reps.rs; find $d/server/crates $d/migrations -type f -exec touch {} +
  (cd $d/server && CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_reps --no-run) > /tmp/b.log 2>&1 || { grep -E '^error' -A8 /tmp/b.log | head -60; exit 1; }
  cp $new/server/$(grep -o "target/debug/deps/zz_reps-[0-9a-f]*" /tmp/b.log | tail -1) /tmp/bin_${s:0:8}; echo "BUILT ${s:0:8} $(git -C $d log -1 --format=%H)"; done
for t in 1 0; do for j in on off; do psql "$A" -qXc "alter system set jit = $j" -c "select pg_reload_conf()" > /dev/null; sleep 1
  for s in "$@"; do v=${s:0:8}; d=$new; [ $s = here ] || d=/tmp/$s
    (cd $d/server/crates/ownhealth-api && OH_TENTH=$t OH_WHAT="$v tenth$t" OH_JIT=$j OH_CASES=analysed timeout 900 /tmp/bin_$v every_repeat --nocapture --test-threads=1) > /tmp/r.log 2>&1; r=$?
    grep -oE "REP .*" /tmp/r.log; grep -E "^Error|panicked" -A2 /tmp/r.log | cut -c1-300; echo "=== $v tenth $t jit $j rc=$r"; [ $r = 0 ] || rc=1; done; done; done; exit $rc
