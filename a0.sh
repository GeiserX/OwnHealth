set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked -p ownhealth-api --test zz_pair -- --nocapture > /tmp/a.log 2>&1; a=$?
grep -E "^(STORED|SURFACES|CONTROL|DIFF|test |error|Error)|panicked|-->|test result" -A2 /tmp/a.log | cut -c1-9000; exit $a
