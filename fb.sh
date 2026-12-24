set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD
git -c protocol.version=2 fetch -q --depth 1 origin tag v1.0.6; git -c protocol.version=2 fetch -q --depth 1 origin 806fec7f619e9592c2cac6bd9cc3bbe03afc62fc
git worktree add -q /tmp/old v1.0.6; git worktree add -q /tmp/main 806fec7f619e9592c2cac6bd9cc3bbe03afc62fc
for d in /tmp/old /tmp/main; do git -C $d log -1 --format='TREE %H'; cp fb_old.rs $d/server/crates/ownhealth-api/tests/zz_kinds.rs; mkdir -p $d/server/static; done
sed -i '/recheck_stored_flags/d' /tmp/old/server/crates/ownhealth-api/tests/zz_kinds.rs
cp fb_new.rs server/crates/ownhealth-api/tests/zz_kinds.rs; mkdir -p /tmp/oh-keep
run(){ find $2/server/crates $2/migrations -type f -exec touch {} +; (cd $2/server && OH_STAGE=$1 CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_kinds -- --nocapture) > /tmp/$1.log 2>&1; rc=$?
  echo "=== $1 rc=$rc"; grep -E "^(STATUS|ROW|EXPORT|test |Error|error|thread)|-->|panicked|test result" /tmp/$1.log | cut -c1-1500; [ $rc = 0 ] || { tail -40 /tmp/$1.log; exit 1; }; }
run old /tmp/old; run main /tmp/main; run new $new
cd /tmp/oh-keep; for f in export*none; do for s in "same variant" "own variant"; do g="${f% none} $s"; cmp -s "$f" "$g" && echo "EXPORTSAME $g" || { echo "EXPORTDIFF $g"; diff "$f" "$g" | cut -c1-600 | head -8; }; done; done
