set -euo pipefail
F=crates/ownhealth-api/src/routes/genome/events.rs
t(){ cargo test --locked -p ownhealth-api --test genome_events "$@"; }
echo "=== 1. the fix under test"
t
echo "=== 2. the same tests with the child's filter taken out"
sed -i '/rows.retain(|r| !(gate.minor/d' "$F"; git diff --stat -- "$F"; ! grep -q 'rows.retain' "$F"
rc=0; t a_change_without_a_site > /tmp/red.log 2>&1 || rc=$?
cat /tmp/red.log
echo "=== RESULT without the filter rc=$rc"
test "$rc" = 101; grep -q 'genome_events.rs:.*:' /tmp/red.log; grep -q 'test result: FAILED. 0 passed; 1 failed' /tmp/red.log
