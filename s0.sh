set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; rc=0
cp speed.rs /tmp/speed.rs
run(){ mkdir -p $2/server/static; cp /tmp/speed.rs $2/server/crates/ownhealth-api/tests/zz_speed.rs; find $2/server/crates $2/migrations -type f -exec touch {} +
  (cd $2/server && CARGO_TARGET_DIR=$new/server/target timeout 900 cargo test --locked -p ownhealth-api --test zz_speed -- --nocapture) > /tmp/$1.log 2>&1; r=$?; echo "=== $1 rc=$r"; [ $r = 0 ] || rc=1
  grep -E "^(SQL|TIME|QUERY|PLAN|error|Error|test )|-->|panicked|test result" -A1 /tmp/$1.log | grep -v "^--$" | cut -c1-260; }
for s in a2c02a1ff91c07bb802f884ba61fa3252fff9d08 bf5a5294d0f73999dc978586cc1000d947ec930d 6db0caca49844df1c493eb38c11c20ecce657587; do
  git -c protocol.version=2 fetch -q --depth 1 origin $s; git worktree add -q /tmp/$s $s; git -C /tmp/$s log -1 --format='TREE %H'; done
run next $new; for s in a2c02a1ff91c07bb802f884ba61fa3252fff9d08 bf5a5294d0f73999dc978586cc1000d947ec930d 6db0caca49844df1c493eb38c11c20ecce657587; do run ${s:0:8} /tmp/$s; done; exit $rc
