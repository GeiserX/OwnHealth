set -euo pipefail
new=$PWD
git -c protocol.version=2 fetch -q --depth 1 origin tag v1.0.6
git worktree add -q /tmp/old v1.0.6; git -C /tmp/old log -1 --format='OLD %H %D'
cp pairs_old.rs /tmp/old/server/crates/ownhealth-api/tests/zz_pairs.rs
mkdir -p /tmp/old/server/static /tmp/oh-keep
F='^(COUNT|GONE|HINT|FAULT|NAMED|test |thread|Error|error)|-->|panicked|OLD'
show(){ tee /tmp/$1.log | grep -E "$F" | cut -c1-1500 || true; }
(cd /tmp/old/server && OH_STAGE=old CARGO_TARGET_DIR=$new/target cargo test --locked -p ownhealth-api --test zz_pairs -- --nocapture 2>&1) | show old
grep -q "test result: ok. 7 passed" /tmp/old.log
mv pairs_new.rs crates/ownhealth-api/tests/zz_pairs.rs
OH_STAGE=new cargo test --locked -p ownhealth-api --test zz_pairs -- --nocapture 2>&1 | show new
grep -q "test result: ok. 7 passed" /tmp/new.log
