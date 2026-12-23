set -euo pipefail
TIP=$(git rev-parse HEAD); T=crates/ownhealth-ops/tests/old_backup.rs
cp $T /tmp/old_backup.rs; cp Cargo.lock crates/ownhealth-ops/Cargo.toml /tmp/
git fetch -q --depth 1 origin 89425021afbcae4b3e4eda3a73a83964e51bde4b
git fetch -q --depth 1 origin a1df17468513497bc759a4a94512341275d82e56
t(){ cargo test --locked -p ownhealth-ops --test old_backup -- --exact --nocapture "$@"; }
echo "=== 1. write both backups with the code before #561 (89425021)"
git checkout -qf 89425021afbcae4b3e4eda3a73a83964e51bde4b
cp /tmp/Cargo.lock .; cp /tmp/Cargo.toml crates/ownhealth-ops/; cp /tmp/old_backup.rs $T
git diff --stat; t write_old; test -s /tmp/old-hidden-newer/facts.json; test -s /tmp/old-hidden-older/facts.json
echo "=== 2. check them with the first fix, which corrects only the count (a1df1746)"
git checkout -qf a1df17468513497bc759a4a94512341275d82e56; cp /tmp/old_backup.rs $T
# a1df1746 lacks one error conversion and does not compile; this adds it and changes nothing else
sed -i 's|^    state_hash(&body_from(&ev, &\*load_pack()?))$|    Ok(state_hash(\&body_from(\&ev, \&*load_pack()?))?)|' crates/ownhealth-rules/src/lib.rs
git diff -- crates/ownhealth-rules/src/lib.rs; grep -q 'Ok(state_hash(&body_from(&ev, &\*load_pack()?))?)' crates/ownhealth-rules/src/lib.rs
cargo test --locked -p ownhealth-ops --test old_backup --no-run
older=0; t check_hidden_older || older=$?
newer=0; t check_hidden_newer || newer=$?
echo "FIRST FIX older=$older newer=$newer"
echo "=== 3. check them with the fix under test ($TIP)"
rm $T; git checkout -qf "$TIP"; touch $T
t check_hidden_newer check_hidden_older 2>&1 | tee /tmp/step3.log
grep -q "CURRENT norm-0.1.10+" /tmp/step3.log || { echo "NOT the new rule version"; exit 1; }
echo "=== RESULT: first fix older=$older newer=$newer, fix under test: both ok"
