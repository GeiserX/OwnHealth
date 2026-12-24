set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; s=6db0caca49844df1c493eb38c11c20ecce657587; d=$new
psql "$OWNHEALTH_TEST_ADMIN_URL" -qXc "alter system set jit = off" -c "select pg_reload_conf()" > /dev/null; sleep 1; echo "jit $(psql "$OWNHEALTH_TEST_ADMIN_URL" -qXAtc "show jit")"
[ -z "$s" ] || { git fetch -q --depth 1 origin $s; git worktree add -q /tmp/$s $s; d=/tmp/$s; }
git -C $d log -1 --format='TREE %H'; mkdir -p $d/server/static; cp $new/speed.rs $d/server/crates/ownhealth-api/tests/zz_speed.rs; find $d/server/crates $d/migrations -type f -exec touch {} +
cd $d/server && CARGO_TARGET_DIR=$new/server/target timeout 9000 cargo test --locked -p ownhealth-api --test zz_speed which_lines -- --nocapture > /tmp/i.log 2>&1; rc=$?
grep -E "^(IDS|KEYS|error|Error|test )|-->|panicked|test result" -A1 /tmp/i.log | grep -v "^--$"; exit $rc
