set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; rc=0; cp speed.rs /tmp/speed.rs
V="a2c02a1ff91c07bb802f884ba61fa3252fff9d08 bf5a5294d0f73999dc978586cc1000d947ec930d 6db0caca49844df1c493eb38c11c20ecce657587 2c7ef952d63f35d842c417b30cee439f4d2fff93"
tree(){ [ $1 = here ] && echo $new || echo /tmp/$1; }
for s in here $V; do d=$(tree $s); [ $s = here ] || { git fetch -q --depth 1 origin $s && git worktree add -q $d $s || exit 1; }
  mkdir -p $d/server/static; cp /tmp/speed.rs $d/server/crates/ownhealth-api/tests/zz_speed.rs; find $d/server/crates $d/migrations -type f -exec touch {} +
  (cd $d/server && CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_speed --no-run) > /tmp/b.log 2>&1 || { echo "NOT BUILT $s"; grep -E "^error" -A4 /tmp/b.log | head -40; exit 1; }
  b=$(grep -o "target/debug/deps/zz_speed-[0-9a-f]*" /tmp/b.log | tail -1); cp $new/server/$b /tmp/bin_${s:0:8}; echo "BUILT ${s:0:8} $(git -C $d log -1 --format=%H)"; done
for s in here $V; do v=${s:0:8}; d=$(tree $s); (cd $d/server/crates/ownhealth-api && timeout 1200 /tmp/bin_$v how_long --nocapture) > /tmp/$v.log 2>&1; r=$?; echo "=== $v rc=$r"; [ $r = 0 ] || rc=1
  grep -E "^(SQL|TIME|QUERY|PLAN|Error|test )|panicked|test result" -A1 /tmp/$v.log | grep -v "^--$" | cut -c1-260; done; exit $rc
