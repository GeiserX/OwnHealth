set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD
T=only_another_genome_file_ends_a_wait_without_a_calls_file; O=server/crates/ownhealth-genome/src/clinvar_older.rs
one(){ (cd server && cargo test --locked -p ownhealth-genome --test clinvar_older $T -- --exact) > /tmp/t.log 2>&1; r=$?; echo "=== $1 rc=$r"; grep -E "^test |^error|panicked|left:|right:|^assertion" -A2 /tmp/t.log | cut -c1-500; }
one "ends a wait, as it is"; [ $r = 0 ] || exit 1
cp older_go.rs $O; one "ends a wait, RED: goes on without a calls file"; [ $r = 101 ] && grep -q "the release of day 12" /tmp/t.log || { echo "NOT ITS ASSERTION"; exit 1; }
git -c protocol.version=2 fetch -q --depth 1 origin tag v1.0.6; git worktree add -q /tmp/old v1.0.6; git -C /tmp/old log -1 --format='TREE %H'
cp wk_old.rs /tmp/old/server/crates/ownhealth-api/tests/zz_weeks.rs; mkdir -p /tmp/old/server/static /tmp/oh-keep; cp wk_new.rs server/crates/ownhealth-api/tests/zz_weeks.rs
cat late.rs >> server/crates/ownhealth-genome/tests/clinvar_older.rs
(cd server && cargo test --locked -p ownhealth-genome --test clinvar_older late_finding -- --exact --nocapture) > /tmp/t.log 2>&1; r=$?; echo "=== late finding rc=$r"; grep -E "^LATE|^error|panicked|left:|right:" -A3 /tmp/t.log | cut -c1-400; [ $r = 0 ] || LATE=1
git checkout -q -- server/crates/ownhealth-genome/tests/clinvar_older.rs
run(){ find $1/server/crates $1/migrations -type f -exec touch {} +; (cd $1/server && CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_weeks -- --nocapture) > /tmp/w.log 2>&1; rc=$?
  echo "=== $1 rc=$rc"; grep -E "^(WEEKS|test |Error|error|thread)|-->|panicked|test result" /tmp/w.log | cut -c1-600; [ $rc = 0 ] || { tail -40 /tmp/w.log; exit 1; }; }
run /tmp/old; run $new; exit ${LATE:-0}
