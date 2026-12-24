set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD
git -c protocol.version=2 fetch -q --depth 1 origin tag v1.0.6; git worktree add -q /tmp/old v1.0.6; git -C /tmp/old log -1 --format='TREE %H'
cp wk_old.rs /tmp/old/server/crates/ownhealth-api/tests/zz_weeks.rs; mkdir -p /tmp/old/server/static /tmp/oh-keep; cp wk_new.rs server/crates/ownhealth-api/tests/zz_weeks.rs
run(){ find $1/server/crates $1/migrations -type f -exec touch {} +; (cd $1/server && CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_weeks -- --nocapture) > /tmp/w.log 2>&1; rc=$?
  echo "=== $1 rc=$rc"; grep -E "^(WEEKS|test |Error|error|thread)|-->|panicked|test result" /tmp/w.log | cut -c1-600; [ $rc = 0 ] || { tail -40 /tmp/w.log; exit 1; }; }
run /tmp/old; run $new
