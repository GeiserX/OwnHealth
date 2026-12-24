set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; rc=0
t(){ d=$1; cat $new/repro.rs >> $d/server/crates/ownhealth-api/tests/genome_minor_rule.rs; mkdir -p $d/server/static; find $d/server/crates $d/migrations -type f -exec touch {} +
 (cd $d/server && CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test genome_minor_rule zz_after_a_retraction -- --nocapture) > /tmp/t.log 2>&1; r=$?; echo "=== $2 rc=$r"; grep -E "^AFTER|^error|panicked|left:|right:|test result" -A4 /tmp/t.log | cut -c1-700; [ $r = 0 ] || rc=1; }
for x in "806fec7f619e9592c2cac6bd9cc3bbe03afc62fc main" "a2c02a1ff91c07bb802f884ba61fa3252fff9d08 train21"; do set -- $x; git -c protocol.version=2 fetch -q --depth 1 origin $1; git worktree add -q /tmp/$2 $1; git -C /tmp/$2 log -1 --format='TREE %H'; t /tmp/$2 $2; done
t $new frozen; exit $rc
